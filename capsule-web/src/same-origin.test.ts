// A page that shows a user's library, a share link or an upload link requests nothing from a third
// party (visual language, Principles): its fonts, styles and images are its own.

import { describe, expect, test } from 'bun:test';
import { existsSync, readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

const SRC = import.meta.dir;

/** Every source file under `src/` that ships, by path relative to it: no test, and no helper of one. */
function sources(): string[] {
    return readdirSync(SRC, { recursive: true, encoding: 'utf8' }).filter(
        (path) =>
            /\.(css|tsx?)$/.test(path) &&
            !/(\.test\.tsx?|[\\/]test-server\.ts)$/.test(path) &&
            !/^(generated|i18n[\\/]messages)[\\/]/.test(path),
    );
}

/** `text` without its comments, which may name any address. */
function withoutComments(text: string): string {
    return text
        .replace(/\/\*[\s\S]*?\*\//g, '')
        .replace(/(^|\s)\/\/.*$/gm, '$1');
}

/**
 * What names another origin and why it loads nothing from it: the development API default, the
 * hand-over of a federated link to the server that issued it, and the source link.
 */
const LINKS = [
    'http://localhost:3000',
    'https://$' + '{loaded.homeServer}/s/',
    'https://github.com/Capsulsaurus/Capsule',
];

describe('same origin', () => {
    test('no shipped source names a third-party address', () => {
        const files = sources();
        expect(files).toContain('index.css');
        const found = files.flatMap((path) => {
            let text = withoutComments(readFileSync(join(SRC, path), 'utf8'));
            for (const link of LINKS) {
                text = text.split(link).join('');
            }
            return [
                ...text.matchAll(
                    /https?:\/\/[^\s"'`)]*|(?<=["'`(])\/\/\w[^\s"'`)]*/g,
                ),
            ].map(([address]) => `${path}: ${address}`);
        });
        expect(found).toEqual([]);
    });

    test('both font families come from files in the tree, with their licence', () => {
        const css = readFileSync(join(SRC, 'index.css'), 'utf8');
        const faces = [
            ...css.matchAll(
                /font-family: "([^"]+)";[^}]*src: url\("([^"]+)"\)/g,
            ),
        ];
        expect(faces.map(([, family]) => family)).toEqual([
            'Geist',
            'Geist Mono',
        ]);
        for (const [, , file] of faces) {
            expect(existsSync(join(SRC, file))).toBe(true);
        }
        expect(existsSync(join(SRC, 'assets/fonts/OFL.txt'))).toBe(true);
    });
});
