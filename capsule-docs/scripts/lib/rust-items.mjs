/**
 * Finds one named item in a Rust source file, so a page can show the item
 * itself instead of a copy. Text only: it knows strings, characters, comments
 * and brackets, which is enough to find where an item ends. Node built-ins only.
 */

const KIND = '(?:struct|enum|trait|type|const|static|fn|mod|macro_rules!)';

/** The offset after the item starting at `start`: its `;` or closing brace. */
function itemEnd(source, start) {
    let depth = 0;
    for (let i = start; i < source.length; i++) {
        const c = source[i];
        if (source.startsWith('//', i)) {
            i = source.indexOf('\n', i);
            if (i === -1) return source.length;
        } else if (source.startsWith('/*', i)) {
            i = source.indexOf('*/', i) + 1;
        } else if (c === '"') {
            for (i++; i < source.length && source[i] !== '"'; i++)
                if (source[i] === '\\') i++;
        } else if (
            c === "'" &&
            /^'(?:\\.[^']*|[^\\'])'/.test(source.slice(i, i + 12))
        ) {
            i = source.indexOf("'", i + (source[i + 1] === '\\' ? 3 : 2));
        } else if (c === '{' || c === '(' || c === '[') depth++;
        else if (c === '}' || c === ')' || c === ']') {
            depth--;
            if (depth === 0 && c === '}') return i + 1;
        } else if (c === ';' && depth === 0) return i + 1;
    }
    return source.length;
}

/**
 * @param {string} source
 * @param {string} symbol
 * @returns {{ line: number, text: string } | null} A function is cut to its
 *   signature.
 */
export function rustItem(source, symbol) {
    if (!/^\w+$/.test(symbol)) return null;
    const found = new RegExp(
        `^[ \\t]*(?:pub(?:\\([^)]*\\))?\\s+)?(?:(?:const|async|unsafe)\\s+)*${KIND}\\s+${symbol}\\b`,
        'm',
    ).exec(source);
    if (!found) return null;
    const start = found.index;
    let text = source.slice(start, itemEnd(source, start));
    if (/\bfn\s/.test(found[0])) text = `${text.split('{', 1)[0].trimEnd()};`;
    const indent = /^[ \t]*/.exec(text)?.[0] ?? '';
    return {
        line: source.slice(0, start).split('\n').length,
        text: text
            .split('\n')
            .map((line) =>
                line.startsWith(indent) ? line.slice(indent.length) : line,
            )
            .join('\n'),
    };
}

/** `:source[SYMBOL]{file="…"}` or `:size[…]{…}` in a sentence. */
const INLINE = /(?<![:`]):(?:source|size)\[([^\]]+)\]\{file="([^"]+)"[^}]*\}/g;
/** `::source{file="…" symbol="…"}` on a line of its own. */
const EMBED = /^::source\{file="([^"]+)" symbol="([^"]+)"\}\s*$/gm;

/** @param {string} source */
export const embedsOf = (source) =>
    [
        ...[...source.matchAll(EMBED)].map((match) => ({
            file: match[1],
            symbol: match[2],
            index: match.index,
        })),
        ...[...source.matchAll(INLINE)].map((match) => ({
            file: match[2],
            symbol: match[1],
            index: match.index,
        })),
    ].map(({ index, ...embed }) => ({
        ...embed,
        line: source.slice(0, index).split('\n').length,
    }));

/**
 * The bytes a constant counts, or that the one byte array of a type holds:
 * numbers and other constants of the same file, added up.
 *
 * @param {string} source
 * @param {string} symbol
 * @returns {number | null}
 */
export function byteSize(source, symbol) {
    const text = rustItem(source, symbol)?.text;
    const sum =
        /\b(?:const|static) \w+: usize = ([^;]+);/.exec(text ?? '')?.[1] ??
        /\[u8; ([^\]]+)\]/.exec(text ?? '')?.[1];
    if (!sum) return null;
    const terms = sum
        .split('+')
        .map((term) => term.trim())
        .map((term) =>
            /^[\d_]+$/.test(term)
                ? Number(term.replaceAll('_', ''))
                : /^\w+$/.test(term) && term !== symbol
                  ? byteSize(source, term)
                  : null,
        );
    return terms.includes(null) ? null : terms.reduce((a, b) => a + b, 0);
}
