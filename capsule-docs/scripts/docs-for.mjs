#!/usr/bin/env node

/**
 * The pages a change answers to: those whose `governs` covers a changed file,
 * then every page that needs one of them. For an agent about to change code.
 *
 *     mise run docs-for -- capsule-core/src/crypto/encryption/stream.rs
 *     mise run docs-for -- --diff origin/master
 */

import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { affectedBy } from '../src/lib/docs-graph.mjs';
import { PAGES } from '../src/lib/docs-map.mjs';
import { git } from './lib/git.mjs';
import { pagesGoverning } from './lib/governs.mjs';
import { pageSources } from './lib/pages.mjs';

const say = (/** @type {string} */ line) => process.stdout.write(`${line}\n`);

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..');
const args = process.argv.slice(2);
const paths =
    args[0] === '--diff'
        ? git(['diff', '--name-only', `${args[1] ?? 'origin/master'}...HEAD`], {
              cwd: root,
              encoding: 'utf8',
          })
              .split('\n')
              .filter(Boolean)
        : args.map((path) => path.replace(/^\.\//, ''));
if (paths.length === 0) {
    say('usage: docs-for <path>... | --diff [base]');
    process.exit(2);
}
const governing = pagesGoverning(pageSources(root), paths);
const all = affectedBy(PAGES, governing);
const file = (slug) => `capsule-docs/src/content/docs/${slug}.md`;
say('Follow and keep current:');
for (const slug of governing) say(`  ${file(slug)}`);
if (governing.length === 0) say('  (no page governs these files)');
const rest = [...all].filter((slug) => !governing.includes(slug));
if (rest.length) say('Rely on those pages, check if the contract moved:');
for (const slug of rest) say(`  ${file(slug)}`);
