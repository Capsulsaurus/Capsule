// Remark plugin: `::source{file="capsule-core/src/…rs" symbol="Name"}` shows
// the item as it is in the code, folded, with a link to the file. In a
// sentence, `:source[Name]{file="…"}` is a button that opens the same thing
// over the text; src/lib/source-popover.mjs opens it for a pointer too. The page
// holds no copy, so there is nothing to drift. A missing item fails the build
// here and in check-docs-truth (scripts/check-page-sources.mjs).
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { visit } from 'unist-util-visit';
import { rustItem } from '../../scripts/lib/rust-items.mjs';

const BLOB = 'https://github.com/Capsulsaurus/Capsule/blob/master';
const el = (hName, children, hProperties = {}) => ({
    type: 'paragraph',
    data: { hName, hProperties },
    children,
});

/** Where the item is, as the words above its code. */
const where = (symbol, path, line) => [
    { type: 'inlineCode', value: symbol },
    { type: 'text', value: ' in ' },
    {
        type: 'link',
        url: `${BLOB}/${path}#L${line}`,
        children: [{ type: 'inlineCode', value: path }],
    },
];

/** @param {{ root: string }} options */
export default function remarkSource({ root }) {
    return (tree, file) => {
        /** @type {Map<string, any>} One panel an item, whoever opens it. */
        const panels = new Map();
        visit(tree, 'textDirective', (node, index, parent) => {
            if (node.name !== 'source') return;
            const path = node.attributes?.file;
            const symbol = node.children
                .map((child) => ('value' in child ? child.value : ''))
                .join('');
            const item =
                path &&
                rustItem(readFileSync(join(root, path), 'utf8'), symbol);
            if (!item)
                throw new Error(
                    `${file.path}: :source names ${symbol} in ${path}, which is not there`,
                );
            const key = `${path} ${symbol}`;
            const id = panels.get(key)?.id ?? `source-${panels.size + 1}`;
            panels.set(key, { id, symbol, path, item });
            parent.children[index] = el(
                'button',
                [{ type: 'inlineCode', value: symbol }],
                {
                    type: 'button',
                    className: ['source-ref'],
                    popoverTarget: id,
                    ariaLabel: `${symbol}, show its source`,
                },
            );
        });
        for (const { id, symbol, path, item } of panels.values())
            tree.children.push(
                el(
                    'div',
                    [
                        el('p', where(symbol, path, item.line)),
                        { type: 'code', lang: 'rust', value: item.text },
                    ],
                    {
                        id,
                        popover: 'auto',
                        className: ['source-panel'],
                        dataPagefindIgnore: 'all',
                    },
                ),
            );
        visit(tree, 'leafDirective', (node, index, parent) => {
            if (node.name !== 'source') return;
            const { file: path, symbol } = node.attributes ?? {};
            const item =
                path &&
                symbol &&
                rustItem(readFileSync(join(root, path), 'utf8'), symbol);
            if (!item)
                throw new Error(
                    `${file.path}: ::source names ${symbol} in ${path}, which is not there`,
                );
            parent.children[index] = el(
                'details',
                [
                    el('summary', where(symbol, path, item.line)),
                    { type: 'code', lang: 'rust', value: item.text },
                ],
                { className: ['source-embed'] },
            );
        });
    };
}
