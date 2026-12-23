/**
 * Source-comment link check.
 *
 * Code comments cite design docs two ways, and a doc rename breaks both
 * silently because neither `starlight-links-validator` nor the cross-links
 * check reads source files:
 *
 *   - a Markdown link in a doc comment, relative to the source file:
 *     `[Bounds](../../capsule-docs/src/content/docs/design/x.md#bounds)`
 *   - a bare site path in prose: `design/filesystem/server.md#sessions`
 *
 * Both must name an existing page, and an anchor must name a heading or a rule
 * on it.
 *
 * An applied server migration is exempt: the server checksums its source and
 * refuses to start if it changed, so a doc rename must never edit one.
 */

import { existsSync, readFileSync, statSync } from 'node:fs';
import { dirname, join, normalize, sep } from 'node:path';
import { headingAnchors } from './lib/markdown.mjs';
import { ruleAnchor, rulesOf } from './lib/rules.mjs';
import { walkFiles } from './lib/walk.mjs';

const SITE_CONTENT = 'capsule-docs/src/content/docs';

/** Source languages whose comments cite the docs. */
const SOURCE_EXTENSIONS = ['.rs', '.swift', '.kt', '.kts', '.ts', '.tsx'];

/** A server migration: its source is checksummed once applied, so it is frozen. */
const FROZEN_MIGRATION =
    /^capsule-server\/migration\/src\/m\d{8}_\d{6}_[\w]+\.rs$/;

/** `](target.md#anchor)` — a Markdown link to a doc page. */
const MARKDOWN_LINK = /\]\(\s*<?([^)\s>]+\.mdx?)(?:#([^)\s>]+))?>?\s*\)/g;

/** A bare site path, not the tail of a longer path or a link target. */
const BARE_PATH =
    /(?<![\w./-])(?<!\]\()((?:design|development|guides|features)\/[\w/-]+\.mdx?)(?:#([\w-]+(?:\.\d+)*))?/g;

/**
 * @param {string} root Absolute repo root.
 * @returns {{ findings: string[], checked: number }}
 */
export function checkSourceLinks(root) {
    const findings = [];
    let checked = 0;

    const anchorCache = new Map();
    const anchorsOf = (relPath) => {
        if (!anchorCache.has(relPath)) {
            const page = readFileSync(join(root, relPath), 'utf8');
            const anchors = headingAnchors(page);
            for (const { label } of rulesOf(page))
                anchors.add(ruleAnchor(label));
            anchorCache.set(relPath, anchors);
        }
        return anchorCache.get(relPath);
    };

    const verify = (at, shown, relPath, anchor) => {
        checked += 1;
        const abs = join(root, relPath);
        if (!existsSync(abs) || statSync(abs).isDirectory()) {
            findings.push(`${at}  ${shown}  no such page`);
            return;
        }
        if (anchor && !anchorsOf(relPath).has(anchor.toLowerCase())) {
            findings.push(`${at}  ${shown}  ${relPath} has no #${anchor}`);
        }
    };

    const sources = walkFiles(
        root,
        (rel) =>
            SOURCE_EXTENSIONS.some((ext) => rel.endsWith(ext)) &&
            !FROZEN_MIGRATION.test(rel),
    );

    for (const source of sources) {
        const lines = readFileSync(join(root, source), 'utf8').split('\n');
        lines.forEach((text, index) => {
            const at = `${source}:${index + 1}`;
            for (const match of text.matchAll(MARKDOWN_LINK)) {
                const [, target, anchor] = match;
                if (/^[a-z][a-z0-9+.-]*:/i.test(target)) continue;
                const resolved = normalize(join(dirname(source), target))
                    .split(sep)
                    .join('/');
                verify(at, target, resolved, anchor);
            }

            for (const match of text.matchAll(BARE_PATH)) {
                const [whole, path, anchor] = match;
                verify(at, whole, `${SITE_CONTENT}/${path}`, anchor);
            }
        });
    }

    return { findings, checked };
}

/** @param {{ findings: string[], checked: number }} result */
export function reportSourceLinks({ findings, checked }) {
    if (findings.length === 0) {
        return `source-links: ${checked} doc reference(s) in source comments, all resolve.`;
    }
    return [
        `source-links: ${findings.length} broken doc reference(s) in source comments.`,
        '',
        ...findings.map((f) => `  ${f}`),
        '',
        `source-links failed: ${findings.length} broken of ${checked} checked.`,
    ].join('\n');
}

export const sourceLinksCheck = {
    name: 'source-links',
    run: checkSourceLinks,
    report: reportSourceLinks,
};
