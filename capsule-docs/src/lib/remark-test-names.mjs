// Remark plugin: `path.rs::test_name` in inline code shows as the test's name,
// linked to its line, with the whole path as a tooltip. The page keeps the
// full name, which is what check-docs-truth resolves
// (scripts/lib/test-names.mjs).
import { visit } from 'unist-util-visit';
import { testResolver } from '../../scripts/lib/test-names.mjs';

const BLOB = 'https://github.com/Capsulsaurus/Capsule/blob/master';

/** A long name as code that may wrap after an underscore. */
const wrapping = (/** @type {string} */ name) => ({
    type: 'emphasis',
    data: { hName: 'code' },
    children: name
        .split(/(?<=_)/)
        .flatMap((value, index) => [
            ...(index
                ? [{ type: 'emphasis', data: { hName: 'wbr' }, children: [] }]
                : []),
            { type: 'text', value },
        ]),
});

/** @param {{ root: string }} options */
export default function remarkTestNames({ root }) {
    const resolve = testResolver(root);
    return (tree, file) => {
        visit(tree, 'inlineCode', (node, index, parent) => {
            if (parent.type === 'link') return;
            const found = resolve(node.value);
            if (!found) return;
            if ('error' in found)
                throw new Error(`${file.path}: ${node.value} ${found.error}`);
            parent.children[index] = {
                type: 'link',
                url: `${BLOB}/${found.file}#L${found.line}`,
                title: `${found.file}::${found.test}`,
                data: { hProperties: { className: ['test-ref'] } },
                children: [wrapping(found.test)],
            };
        });
    };
}
