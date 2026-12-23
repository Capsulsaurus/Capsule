/**
 * Where a test named on a page is: `path.rs::test_name`. The path may be cut
 * to its end (`stream/tests.rs`), as long as one file with that end holds the
 * test. Node built-ins only.
 */

import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { walkFiles } from './walk.mjs';

const TEST = /^([\w./-]+\.(?:rs|swift|kt))::([\w:]+)$/;
/** Every such name in a page's inline code. */
const IN_PAGE = /`([\w./-]+\.(?:rs|swift|kt)::[\w:]+)`/g;

/** @param {string} source A page, its fences blanked. */
export const testNamesOf = (source) =>
    source.split('\n').flatMap((text, index) =>
        [...text.matchAll(IN_PAGE)].map(([, name]) => ({
            name,
            line: index + 1,
        })),
    );

/**
 * A resolver over one checkout, reading each file at most once.
 *
 * @param {string} root
 * @returns {(name: string) => undefined | { error: string }
 *   | { file: string, line: number, test: string }} Undefined for text that is
 *   not a test's name.
 */
export function testResolver(root) {
    /** @type {Map<string, string[]> | undefined} Paths by file name. */
    let byName;
    const lines = new Map();
    const linesOf = (file) => {
        if (!lines.has(file))
            lines.set(file, readFileSync(join(root, file), 'utf8').split('\n'));
        return lines.get(file);
    };
    return (name) => {
        const match = TEST.exec(name);
        if (!match) return undefined;
        const [, path, item] = match;
        const test = item.split('::').at(-1);
        byName ??= Map.groupBy(
            walkFiles(root, (rel) => /\.(?:rs|swift|kt)$/.test(rel)),
            (file) => file.split('/').at(-1),
        );
        const defined = new RegExp(`\\b(?:fn|func|fun)\\s+${test}\\b`);
        const found = (byName.get(path.split('/').at(-1)) ?? [])
            .filter((file) => file === path || file.endsWith(`/${path}`))
            .map((file) => ({
                file,
                line: linesOf(file).findIndex((text) => defined.test(text)) + 1,
                test,
            }))
            .filter(({ line }) => line > 0);
        const exact = found.find(({ file }) => file === path);
        if (exact || found.length === 1) return exact ?? found[0];
        return {
            error: found.length
                ? `is in ${found.map(({ file }) => file).join(' and ')}: write more of its path`
                : 'names no test',
        };
    };
}
