// Remark plugin: `:size[DEK_PUBLIC_LEN]{file="…"}` is that many bytes, read from
// the code, so a page states a size without holding a copy of it. The symbol is
// a constant or a type around one byte array; `times` multiplies it.
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { visit } from 'unist-util-visit';
import { byteSize } from '../../scripts/lib/rust-items.mjs';

/** @param {{ root: string }} options */
export default function remarkSize({ root }) {
    return (tree, file) => {
        visit(tree, 'textDirective', (node, index, parent) => {
            if (node.name !== 'size') return;
            const { file: path, times = '1' } = node.attributes ?? {};
            const symbol = node.children.map(({ value }) => value).join('');
            const size =
                path &&
                byteSize(readFileSync(join(root, path), 'utf8'), symbol);
            if (!size)
                throw new Error(
                    `${file.path}: :size cannot read ${symbol} in ${path}`,
                );
            const bytes = (size * Number(times)).toLocaleString('en');
            parent.children[index] = { type: 'text', value: `${bytes} bytes` };
        });
    };
}
