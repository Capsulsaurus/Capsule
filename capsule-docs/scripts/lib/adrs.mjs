/** The decision records under `adr/`, by number. Node built-ins only. */

import { existsSync, readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

/**
 * @typedef {object} Adr
 * @property {string} file Repo-relative path.
 * @property {string} title The decision, without its number.
 * @property {string} status `accepted`, `superseded` or `proposed`.
 */

/**
 * @param {string} source
 * @param {string} file
 * @returns {Adr}
 */
export function parseAdr(source, file) {
    const title = /^# ADR-\d{4} — (.+)$/m.exec(source)?.[1].trim();
    const status = /^- \*\*Status:\*\* (accepted|superseded|proposed)\b/m.exec(
        source,
    )?.[1];
    if (!title || !status)
        throw new Error(`${file}: no "# ADR-NNNN — title" or no known Status`);
    return { file, title, status };
}

/** @param {string} root @returns {Map<string, Adr>} */
export function adrs(root) {
    const dir = join(root, 'adr');
    if (!existsSync(dir)) return new Map();
    return new Map(
        readdirSync(dir)
            .filter((name) => /^\d{4}-.+\.md$/.test(name))
            .sort()
            .map((name) => [
                name.slice(0, 4),
                parseAdr(readFileSync(join(dir, name), 'utf8'), `adr/${name}`),
            ]),
    );
}
