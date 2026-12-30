/**
 * The generated `/reference/metadata/` page.
 *
 * `capsule-core/metadata-schema.json` describes the sidecar's Rust types, and this module renders
 * it. The artifact names every file it was generated from with its SHA-256, so a description
 * older than the code is detectable with no Rust toolchain, and every type is in exactly one
 * section.
 *
 * Both hold on every docs build (`gen-reference.mjs`), Cloudflare's included, and in
 * `docs-truth`. Unlike the freshness warning in `staleness.mjs`, neither is ever skipped: a push
 * that bypassed the Rust gate must still not publish an outdated schema.
 */

import { createHash } from 'node:crypto';
import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { slugify } from './markdown.mjs';

/** Repo-relative path of the committed artifact. */
export const ARTIFACT = 'capsule-core/metadata-schema.json';

/** The page whose rules the types' comments name by label. */
const RULES_PAGE = 'design/metadata';

/**
 * The page's sections, in reading order, and the types each shows. A type in none, or in two,
 * fails the build.
 *
 * @type {{ title: string, intro?: string, types: string[] }[]}
 */
export const SECTIONS = [
    {
        title: 'Sidecar',
        intro: 'The document itself. A key is written always, once its register is first written, or only when it has a value.',
        types: ['SidecarV1'],
    },
    {
        title: 'Value Types',
        types: [
            'Dimensions',
            'Lqip',
            'CameraId',
            'StackMembership',
            'Attachment',
            'Region',
            'CopiedFrom',
            'RegionShape',
            'Gps',
            'GpsCapture',
            'Altitude',
            'GpsAccuracy',
            'Bearing',
            'HybridSignature',
            'Sensitivity',
        ],
    },
    {
        title: 'CRDT Types',
        intro: 'The shape of each merged value on the wire, over its value type `T`. How each merges is [](/design/metadata/#collaborative-metadata).',
        types: ['Lww', 'LwwLatest', 'Stamped', 'OrSet', 'AddId', 'AiTag'],
    },
    {
        title: 'Capture and Video Facts',
        types: ['CaptureTz', 'SourceTimes', 'CaptureSettings', 'VideoInfo'],
    },
    { title: 'Edits', types: ['EditRecipe', 'CropRect'] },
    {
        title: 'Closed Value Sets',
        intro: 'Adding a value needs a new protocol version ([](/design/metadata/#closed-enum-value-sets)).',
        types: [
            'content_type',
            'CullFlag',
            'StackType',
            'StackRole',
            'GpsSource',
            'CaptureSource',
            'CaptureTzSource',
            'GpsDatum',
            'HeightReference',
            'AccuracyKind',
            'NorthReference',
            'DatumAmbiguity',
            'MediaSubtype',
        ],
    },
    {
        title: 'Library Settings',
        intro: 'The document for settings that belong to the owner and to no asset ([](/design/metadata/settings/)).',
        types: ['LibrarySettingsV1'],
    },
];

/** Artifact format version this renderer understands. */
const FORMAT = 1;

const FIX = 'run `mise run metadata-schema` and commit the result';

const PRESENCE = {
    required: 'always',
    optional: 'optional',
    register: 'once written',
};

/** `Lww<T>` is headed, linked and listed as `Lww`. */
const baseName = (name) => name.replace(/<T>$/, '');

/** @param {string} root @returns {Record<string, any>} */
export function readArtifact(root) {
    const artifact = JSON.parse(readFileSync(join(root, ARTIFACT), 'utf8'));
    if (artifact.schema !== FORMAT) {
        throw new Error(
            `${ARTIFACT} has schema ${artifact.schema}; this renderer reads ${FORMAT}`,
        );
    }
    return artifact;
}

/**
 * Why the artifact does not describe the code in this tree; empty when it does.
 *
 * @param {string} root
 * @param {Record<string, any>} artifact
 * @returns {string[]}
 */
export function staleSources(root, artifact) {
    const sources = Object.entries(artifact.sources ?? {});
    if (sources.length === 0) return [`${ARTIFACT} names no sources; ${FIX}`];
    const findings = [];
    for (const [file, expected] of sources) {
        const path = join(root, file);
        if (!existsSync(path)) {
            findings.push(`${file} is gone, and ${ARTIFACT} names it; ${FIX}`);
            continue;
        }
        const hash = createHash('sha256').update(readFileSync(path));
        if (hash.digest('hex') !== expected) {
            findings.push(`${file} changed after ${ARTIFACT}; ${FIX}`);
        }
    }
    const lock = readFileSync(join(root, 'Cargo.lock'), 'utf8');
    const locked = /name = "schemars"\nversion = "([^"]+)"/.exec(lock)?.[1];
    if (locked !== artifact.schemars) {
        findings.push(
            `schemars is ${locked}, and ${ARTIFACT} was written with ${artifact.schemars}; ${FIX}`,
        );
    }
    return findings;
}

/** `(K3)`, `(A2, A3)` or `(K1–K6)`: rules of the design page. */
const LABELS = /\(([A-Z]\d+)((?:, [A-Z]\d+)*|–[A-Z]\d+)(?=\))/g;

/** Rust-only links (`[`X`](Self::x)`, `[`X`]`) become their text; a site link takes its target's title. */
function prose(doc) {
    return doc
        .replace(/\[([^\]]+)\]\((?!\/|#|https:)[^)]*\)/g, '$1')
        .replace(/\[[^\]]+\]\((\/[^)]*)\)/g, '[]($1)')
        .replace(/\[(`[^`\]]+`)\](?!\()/g, '$1')
        .replace(LABELS, (_, first, rest) =>
            [first, ...rest.split(/, |–/).filter(Boolean)].reduce(
                (text, label, index) =>
                    `${text}${index ? (rest.startsWith('–') ? ' to ' : ', ') : ''}:rule[${RULES_PAGE}#${label}]`,
                '(',
            ),
        )
        .replace(/\|/g, '\\|');
}

/** @param {string[]} head @param {string[][]} rows */
function table(head, rows) {
    const widths = head.map((cell, i) =>
        Math.max(3, cell.length, ...rows.map((row) => row[i].length)),
    );
    const line = (cells) =>
        `| ${cells.map((cell, i) => cell.padEnd(widths[i])).join(' | ')} |`;
    return [
        line(head),
        line(widths.map((width) => '-'.repeat(width))),
        ...rows.map(line),
    ].join('\n');
}

/** A type expression as code, linked to the described or external type it is made of. */
function typeCell(type, names) {
    const external = /\[(\w+)\]\(([^)]+)\)/.exec(type);
    if (external) {
        const text = type.replace(external[0], external[1]);
        return `\`${text}\` ([](${external[2]}))`;
    }
    const words = type.match(/[A-Za-z]\w*/g) ?? [];
    const target = [...words].reverse().find((word) => names.has(word));
    return target ? `\`${type}\` ([](#${slugify(target)}))` : `\`${type}\``;
}

function fieldRows(fields, names) {
    return fields.map((field) => [
        `\`${field.key}\``,
        typeCell(field.type, names),
        PRESENCE[field.presence] ??
            fail(`unknown presence \`${field.presence}\``),
        prose(field.doc),
    ]);
}

function fail(message) {
    throw new Error(`${ARTIFACT}: ${message}`);
}

const FIELD_HEAD = ['Field', 'Type', 'Written', 'Description'];

function renderSidecar(type, names) {
    const groups = Map.groupBy(type.fields, (field) => field.group);
    return [...groups]
        .map(([group, fields]) => {
            const note =
                fields[0].status === 'planned'
                    ? '**Planned**: not implemented. Today a reader keeps each of these keys verbatim as an unknown key.'
                    : `**${group}**`;
            return `${note}\n\n${table(FIELD_HEAD, fieldRows(fields, names))}`;
        })
        .join('\n\n');
}

function renderType(type, names) {
    const parts = [`### ${baseName(type.name)}`];
    const planned = type.status === 'planned' ? '**Planned.** ' : '';
    parts.push(`${planned}${prose(type.doc)}`);
    if (type.kind === 'record') {
        parts.push(table(FIELD_HEAD, fieldRows(type.fields, names)));
    } else if (type.kind === 'enum') {
        parts.push(
            table(
                ['Value', 'Meaning'],
                type.values.map(({ value, doc }) => [
                    `\`${value}\``,
                    prose(doc),
                ]),
            ),
        );
    } else if (type.kind === 'union') {
        parts.push(
            'One of, under its name as the only key:',
            table(
                ['Key', 'Fields', 'Description'],
                type.variants.map(({ key, doc, fields }) => [
                    `\`${key}\``,
                    fields
                        .map((field) => `\`${field.key}: ${field.type}\``)
                        .join(', '),
                    prose(doc),
                ]),
            ),
        );
    } else {
        fail(`unknown kind \`${type.kind}\` of ${type.name}`);
    }
    return parts.join('\n\n');
}

function renderContentTypes(groups) {
    return table(
        ['`content_type`', 'Values'],
        ['images', 'RAW', 'video'].map((group) => [
            group,
            (groups[group] ?? fail(`no content types for ${group}`))
                .map((value) => `\`${value}\``)
                .join(', '),
        ]),
    );
}

/**
 * The page's Markdown below its frontmatter.
 *
 * @param {Record<string, any>} artifact
 * @returns {string}
 */
export function renderSchema(artifact) {
    const names = new Set(artifact.types.map(({ name }) => baseName(name)));
    const unplaced = new Set([...names, 'content_type']);
    const show = (name) => {
        if (!unplaced.delete(name))
            fail(`no type \`${name}\`, or it is in two sections`);
        if (name === 'content_type')
            return renderContentTypes(artifact.content_types);
        const type = artifact.types.find((t) => baseName(t.name) === name);
        return name === 'SidecarV1'
            ? renderSidecar(type, names)
            : renderType(type, names);
    };
    const sections = SECTIONS.map(({ title, intro, types }) =>
        [`## ${title}`, ...(intro ? [intro] : []), ...types.map(show)].join(
            '\n\n',
        ),
    );
    if (unplaced.size > 0) fail(`no section shows ${[...unplaced].join(', ')}`);
    return `${sections.join('\n\n')}\n`;
}

/**
 * Every reason the published schema would not be the code's; empty when it is.
 *
 * @param {string} root
 * @returns {string[]}
 */
export function schemaFindings(root) {
    try {
        const artifact = readArtifact(root);
        renderSchema(artifact);
        return staleSources(root, artifact);
    } catch (error) {
        return [String(error.message)];
    }
}
