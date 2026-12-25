/**
 * What the repository has that the docs map (src/lib/docs-map.mjs) must match.
 * Shared by the docs-truth check and the map's tests. Needs Bun for its TOML
 * parser, and no installed package.
 */

import { readdirSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { mapFindings } from '../../src/lib/docs-graph.mjs';
import { COMPONENTS, PAGES, SUBSYSTEMS } from '../../src/lib/docs-map.mjs';

export const MAP = {
    components: COMPONENTS,
    subsystems: SUBSYSTEMS,
    pages: PAGES,
};

/** Crates that are bindings, harnesses or tooling: no design page describes them. */
export const UNMAPPED = [
    'capsule-core-ffi',
    'capsule-e2e',
    'capsule-server/migration',
    'capsule-sandbox',
    'capsule-test-postgres',
    'capsule-wasm',
    'xtask',
];

const CONTENT = 'capsule-docs/src/content/docs';

/**
 * Every authored page under design/ and development/, by Starlight's own rule:
 * its Markdown extensions, and no path segment starting with `_`.
 *
 * @param {string} root
 * @returns {{ slug: string, maturity: string | undefined }[]}
 */
export function authoredPages(root) {
    return ['design', 'development'].flatMap((section) =>
        readdirSync(resolve(root, CONTENT, section), { recursive: true })
            .map((path) => String(path).replaceAll('\\', '/'))
            .filter((path) =>
                /\.(md|mdx|markdown|mdown|mkdn|mkd|mdwn)$/.test(path),
            )
            .filter((path) => !/(^|\/)_/.test(path))
            .map((path) => ({
                slug: `${section}/${path}`
                    .replace(/\.\w+$/, '')
                    .replace(/\/index$/, ''),
                maturity: /^---\n(?:(?!---).*\n)*?maturity: *(\w+)/.exec(
                    readFileSync(resolve(root, CONTENT, section, path), 'utf8'),
                )?.[1],
            })),
    );
}

/** The crates a manifest links normally or at build time, on any target. */
export function dependencies(manifest) {
    const toml = Bun.TOML.parse(manifest);
    return [toml, ...Object.values(toml.target ?? {})].flatMap((table) =>
        ['dependencies', 'build-dependencies'].flatMap((kind) =>
            Object.entries(table[kind] ?? {}).map(
                ([name, spec]) => spec.package ?? name,
            ),
        ),
    );
}

/** `<dir>/<module>` for each root-level module of each mapped directory. */
export function rootModules(root) {
    return COMPONENTS.flatMap(({ dirs }) => dirs).flatMap((dir) => {
        const names = readdirSync(resolve(root, dir, 'src'))
            .map((name) => name.replace(/\.rs$/, ''))
            .filter((name) => !['lib', 'main', 'bin'].includes(name));
        return [...new Set(names)].map((name) => `${dir}/${name}`);
    });
}

/** Workspace crates the map neither owns nor exempts. @param {string} root */
export function unmappedCrates(root) {
    const { workspace } = Bun.TOML.parse(
        readFileSync(resolve(root, 'Cargo.toml'), 'utf8'),
    );
    const known = [...COMPONENTS.flatMap(({ dirs }) => dirs), ...UNMAPPED];
    return workspace.members.filter((member) => !known.includes(member));
}

/** Crate dependencies that point up the component order. @param {string} root */
export function upwardDependencies(root) {
    const owner = new Map(
        COMPONENTS.flatMap((c) => c.dirs.map((dir) => [dir, c])),
    );
    return [...owner].flatMap(([dir, component]) =>
        dependencies(readFileSync(resolve(root, dir, 'Cargo.toml'), 'utf8'))
            .filter(
                (name) =>
                    UNMAPPED.includes(name) ||
                    (owner.get(name)?.rank ?? 0) > component.rank,
            )
            .map((name) => `${dir} depends on ${name}`),
    );
}

/**
 * Every disagreement between the map and the repository.
 *
 * @param {string} root
 * @returns {string[]}
 */
export function treeFindings(root) {
    const pages = authoredPages(root);
    const proposed = new Set(
        pages.filter(({ maturity }) => maturity).map(({ slug }) => slug),
    );
    return [
        ...mapFindings(MAP, {
            slugs: pages.map(({ slug }) => slug),
        }),
        ...unmappedCrates(root).map(
            (crate) => `crate ${crate} is neither mapped nor exempt`,
        ),
        ...upwardDependencies(root).map(
            (edge) => `${edge}, against the component order`,
        ),
        ...PAGES.filter(({ slug }) => !proposed.has(slug)).flatMap(
            ({ slug, needs }) =>
                (needs ?? [])
                    .filter((need) => proposed.has(need))
                    .map(
                        (need) =>
                            `${slug} is settled but needs ${need}, which is only proposed`,
                    ),
        ),
    ];
}
