import {
    cpSync,
    mkdtempSync,
    readFileSync,
    rmSync,
    writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import {
    ARTIFACT,
    readArtifact,
    renderSchema,
    schemaFindings,
} from './lib/metadata-schema.mjs';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..');
const SOURCE = 'capsule-core/src/sidecar/region.rs';

describe('the published metadata schema', () => {
    let root;
    const edit = (file, change) => {
        const path = join(root, file);
        writeFileSync(path, change(readFileSync(path, 'utf8')));
    };
    const editArtifact = (change) =>
        edit(ARTIFACT, (text) => {
            const artifact = JSON.parse(text);
            change(artifact);
            return JSON.stringify(artifact);
        });

    beforeEach(() => {
        root = mkdtempSync(join(tmpdir(), 'metadata-schema-'));
        const sources = Object.keys(readArtifact(ROOT).sources);
        for (const file of [ARTIFACT, 'Cargo.lock', ...sources]) {
            cpSync(join(ROOT, file), join(root, file));
        }
    });
    afterEach(() => rmSync(root, { recursive: true }));

    it('is current in this tree', () => {
        expect(schemaFindings(ROOT)).toEqual([]);
    });

    it('refuses a source changed after the artifact', () => {
        edit(SOURCE, (text) => `${text}\n`);
        expect(schemaFindings(root).join()).toContain(`${SOURCE} changed`);
    });

    it('refuses a source that is gone', () => {
        rmSync(join(root, SOURCE));
        expect(schemaFindings(root).join()).toContain(`${SOURCE} is gone`);
    });

    it('refuses another schemars', () => {
        editArtifact((artifact) => {
            artifact.schemars = '0.0.0';
        });
        expect(schemaFindings(root).join()).toContain('schemars is');
    });

    it('refuses an artifact that names no sources', () => {
        editArtifact((artifact) => {
            artifact.sources = {};
        });
        expect(schemaFindings(root).join()).toContain('names no sources');
    });

    it('refuses an artifact format it was not written against', () => {
        editArtifact((artifact) => {
            artifact.schema = 99;
        });
        expect(schemaFindings(root).join()).toContain('schema 99');
    });

    it('refuses a type no section shows, and a section with no type', () => {
        const artifact = readArtifact(ROOT);
        const extra = { ...artifact.types[1], name: 'Unplaced' };
        expect(() =>
            renderSchema({ ...artifact, types: [...artifact.types, extra] }),
        ).toThrow('Unplaced');
        const types = artifact.types.filter(({ name }) => name !== 'Gps');
        expect(() => renderSchema({ ...artifact, types })).toThrow('`Gps`');
    });

    it('shows every field of every type with its comment', () => {
        const page = renderSchema(readArtifact(ROOT));
        for (const type of readArtifact(ROOT).types) {
            for (const { key, doc } of type.fields ?? []) {
                expect(doc, `${type.name}.${key}`).not.toBe('');
                expect(page).toContain(`| \`${key}\``);
            }
        }
    });

    it('cites the rules a comment names by label', () => {
        const page = renderSchema(readArtifact(ROOT));
        expect(page).toContain(
            '(:rule[design/metadata#A2], :rule[design/metadata#A3])',
        );
        expect(page).toContain(
            '(:rule[design/metadata#K1] to :rule[design/metadata#K6])',
        );
        expect(page).not.toMatch(/\([A-Z]\d+[,–)]/);
    });

    it('renders no Rust path as a link', () => {
        expect(renderSchema(readArtifact(ROOT))).not.toMatch(
            /\]\((?:\w+::|crate::|super::)/,
        );
    });
});
