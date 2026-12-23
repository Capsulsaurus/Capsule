// Remark plugin: a nested list in `:::key-tree` is a tree whose entries open.
// An item's first paragraph is what shows, the rest of its text opens under it,
// and its nested list is what hangs from it (global.css draws the lines). It
// stays a plain list wherever the plugin does not run.
import { visit } from 'unist-util-visit';

const wrap = (hName, children) => ({
    type: 'paragraph',
    data: { hName },
    children,
});

export default function remarkKeyTree() {
    return (tree) => {
        visit(tree, 'containerDirective', (node) => {
            if (node.name !== 'key-tree') return;
            node.data = {
                hName: 'div',
                hProperties: { className: ['key-tree'] },
            };
            visit(node, 'listItem', (item) => {
                const [head, ...rest] = item.children;
                const body = rest.filter(({ type }) => type !== 'list');
                const lists = rest.filter(({ type }) => type === 'list');
                item.children = [
                    {
                        type: 'blockquote',
                        data: { hName: 'details' },
                        children: [wrap('summary', head.children), ...body],
                    },
                    ...lists,
                ];
            });
        });
    };
}
