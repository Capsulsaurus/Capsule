// Remark plugin: `:rule[design/x#K1]`, `:rule[K1]` and `:adr[0033]`
// (scripts/lib/refs.mjs) become links that name their target and carry its
// text as a tooltip. A rule becomes an empty site link, which
// remark-link-titles labels like any other, so this runs before it. A target
// that does not exist fails the build.
import { readFileSync } from 'node:fs';
import { isAbsolute, join, relative, sep } from 'node:path';
import { visit } from 'unist-util-visit';
import { adrs } from '../../scripts/lib/adrs.mjs';
import { parseRuleRef } from '../../scripts/lib/refs.mjs';
import { contentFileForRoute } from '../../scripts/lib/routes.mjs';
import { ruleAnchor, ruleTexts } from '../../scripts/lib/rules.mjs';

const BLOB = 'https://github.com/Capsulsaurus/Capsule/blob/master';
const LONGEST = 280;

/** A rule's Markdown as one line of plain text, cut at a word. */
export function plainText(/** @type {string} */ markdown) {
    const text = markdown
        .replace(/:(?:rule|adr)\[(?:[^\]#]*#)?([^\]]*)\]/g, '$1')
        .replace(/ ?\(\[\]\([^)]*\)\)/g, '')
        .replace(/\[([^\]]*)\]\([^)]*\)/g, '$1')
        .replace(/[`*]/g, '')
        .replace(/\s+/g, ' ')
        .trim();
    if (text.length <= LONGEST) return text;
    return `${text.slice(0, text.lastIndexOf(' ', LONGEST))} …`;
}

/** @param {{ contentDir: string, root: string }} options */
export default function remarkReferences({ contentDir, root }) {
    const records = adrs(root);
    const texts = new Map();
    const rulesAt = (/** @type {string} */ page) => {
        if (!texts.has(page)) {
            const rel = contentFileForRoute(contentDir, page);
            texts.set(
                page,
                rel && ruleTexts(readFileSync(join(contentDir, rel), 'utf8')),
            );
        }
        return texts.get(page);
    };
    return (tree, file) => {
        const path = file.path
            ? isAbsolute(file.path)
                ? relative(contentDir, file.path)
                : file.path
            : '';
        const here = path
            .split(sep)
            .join('/')
            .replace(/\.\w+$/, '')
            .replace(/\/index$/, '');
        visit(tree, 'textDirective', (node, index, parent) => {
            if (node.name !== 'rule' && node.name !== 'adr') return;
            const value = node.children
                .map((child) => ('value' in child ? child.value : ''))
                .join('');
            const link =
                node.name === 'rule' ? ruleLink(value, here) : adrLink(value);
            if (typeof link === 'string')
                throw new Error(
                    `${file.path}: :${node.name}[${value}] ${link}`,
                );
            parent.children[index] = link;
        });
    };

    function ruleLink(value, here) {
        const ref = parseRuleRef(value, here);
        if (!ref) return 'is not a label, or a page slug, # and a label';
        const rules = rulesAt(ref.page);
        const text = rules?.get(ref.label);
        if (text === undefined) return 'names no rule';
        const page = value.includes('#') ? `/${ref.page}/` : '';
        return {
            type: 'link',
            url: `${page}#${ruleAnchor(ref.label)}`,
            title: plainText(text),
            data: { hProperties: { className: ['rule-ref'] } },
            children: [],
        };
    }

    function adrLink(value) {
        const adr = records.get(value);
        if (!adr) return 'names no file in adr/';
        const settled = adr.status === 'accepted';
        return {
            type: 'link',
            url: `${BLOB}/${adr.file}`,
            title: plainText(
                settled ? adr.title : `${adr.title} (${adr.status})`,
            ),
            data: {
                hProperties: { className: ['adr-ref'], dataStatus: adr.status },
            },
            children: [
                {
                    type: 'text',
                    value: `ADR-${value}${settled ? '' : ` (${adr.status})`}`,
                },
            ],
        };
    }
}
