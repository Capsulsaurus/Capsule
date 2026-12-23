/**
 * What a design or development page declares about itself and the code: rule
 * blocks are well formed (lib/rules.mjs), every citation of a rule or an ADR
 * resolves and is written as one (lib/refs.mjs), every
 * `::source` and `:source` names an item that exists (lib/rust-items.mjs), every
 * test named is one (lib/test-names.mjs), and every
 * `governs` entry matches a tracked file (lib/governs.mjs).
 */

import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { adrs } from './lib/adrs.mjs';
import { rootModules } from './lib/docs-tree.mjs';
import { governsFindings, pagesGoverning } from './lib/governs.mjs';
import { stripFences } from './lib/markdown.mjs';
import { pageSources } from './lib/pages.mjs';
import { looseRefs, parseRuleRef, refsOf } from './lib/refs.mjs';
import { ruleFindings, rulesOf } from './lib/rules.mjs';
import { embedsOf, rustItem } from './lib/rust-items.mjs';

import { testNamesOf, testResolver } from './lib/test-names.mjs';

/**
 * @param {string} root
 * @param {string[]} [tracked]
 */
export function pageSourceFindings(root, tracked) {
    const pages = pageSources(root);
    tracked ??= execFileSync('git', ['ls-files', '-z'], {
        cwd: root,
        encoding: 'utf8',
        maxBuffer: 1 << 26,
    }).split('\0');
    const findings = governsFindings(pages, tracked);
    for (const module of rootModules(root)) {
        const [dir, name] = module.split('/');
        const paths = tracked.filter(
            (path) =>
                path === `${dir}/src/${name}.rs` ||
                path.startsWith(`${dir}/src/${name}/`),
        );
        if (paths.length > 0 && pagesGoverning(pages, paths).length === 0)
            findings.push(`no page governs ${dir}/src/${name}`);
    }
    const rules = new Map(
        [...pages].map(([slug, source]) => [
            slug,
            new Set(rulesOf(source).map(({ label }) => label)),
        ]),
    );
    const records = adrs(root);
    const resolveTest = testResolver(root);
    for (const [slug, source] of pages) {
        for (const { line, message } of ruleFindings(source))
            findings.push(`${slug}:${line}  ${message}`);
        for (const { file, symbol, line } of embedsOf(source)) {
            const abs = join(root, file);
            if (
                !existsSync(abs) ||
                !rustItem(readFileSync(abs, 'utf8'), symbol)
            )
                findings.push(`${slug}:${line}  no ${symbol} in ${file}`);
        }
        for (const { name, line } of testNamesOf(stripFences(source))) {
            const found = resolveTest(name);
            if (found && 'error' in found)
                findings.push(`${slug}:${line}  ${name} ${found.error}`);
        }
        for (const { line, message } of looseRefs(source))
            findings.push(`${slug}:${line}  ${message}`);
        for (const { kind, value, line } of refsOf(source)) {
            const ref = kind === 'rule' && parseRuleRef(value, slug);
            const found =
                kind === 'adr'
                    ? records.has(value)
                    : ref && rules.get(ref.page)?.has(ref.label);
            if (!found)
                findings.push(`${slug}:${line}  :${kind}[${value}] names none`);
        }
    }
    return { findings, checked: pages.size };
}

export const pageSourcesCheck = {
    name: 'page-sources',
    run: (root) => pageSourceFindings(root),
    report: ({ findings, checked }) =>
        findings.length === 0
            ? `page-sources: ${checked} page(s) checked.`
            : [
                  `page-sources: ${findings.length} finding(s).`,
                  ...findings.map((finding) => `  ${finding}`),
              ].join('\n'),
};
