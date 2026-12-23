// What an audited page rests on: its own row of the docs map and the rules of
// the pages it directly needs. Only their rules, because those are what it
// relies on: a sentence reworded there asks nobody to read this page again. A stamp may pin their digest as `audit.basis`; when it no
// longer matches, the page shows as outdated although its own text is the same.

import { createHash } from 'node:crypto';
import { rulesDigest } from '../../scripts/lib/rules.mjs';
import { PAGES } from './docs-map.mjs';

const sha256 = (/** @type {string} */ text) =>
    `sha256:${createHash('sha256').update(text).digest('hex')}`;

/**
 * The basis digest of a page, or undefined when the map has no row for it or
 * its needs have not been read yet.
 *
 * @param {string} slug
 * @param {(slug: string) => string} readPage The source of a page by slug.
 * @param {import('./docs-map.mjs').Page[]} [pages]
 * @returns {string | undefined}
 */
export function pageBasis(slug, readPage, pages = PAGES) {
    const row = pages.find((page) => page.slug === slug);
    if (!row?.needs) return undefined;
    const needs = [...row.needs].sort();
    return sha256(
        JSON.stringify([
            row.subsystem,
            [...row.owns].sort(),
            needs.map((need) => [need, rulesDigest(readPage(need))]),
        ]),
    );
}
