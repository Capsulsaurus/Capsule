// Remark plugin: `:::background[Low-S signatures]` holds what a reader may not
// know yet and another may skip, folded behind a "?" (global.css).
import { visit } from 'unist-util-visit';

export default function remarkBackground() {
    return (tree, file) => {
        visit(tree, 'containerDirective', (node) => {
            if (node.name !== 'background') return;
            const label = node.children[0]?.data?.directiveLabel
                ? node.children.shift()
                : null;
            if (!label)
                throw new Error(`${file.path}: write :::background[Title]`);
            label.data = { hName: 'summary' };
            node.children.unshift(label);
            node.data = {
                hName: 'details',
                hProperties: { className: ['background'] },
            };
        });
    };
}
