import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';
import { adrs, parseAdr } from '../../scripts/lib/adrs.mjs';
import { looseRefs, parseRuleRef, refsOf } from '../../scripts/lib/refs.mjs';
import remarkReferences, { plainText } from './remark-references.mjs';

const PAGE =
    '---\ntitle: X\n---\n\n:::rules[Keys]{complete}\n\nK1. Every **album** has a key ([](/design/y/)).\n\n:::\n';
const adr = (title, status) =>
    `# ADR-0001 — ${title}\n\n- **Status:** ${status}\n`;

let root;
beforeAll(() => {
    root = mkdtempSync(join(tmpdir(), 'capsule-refs-'));
    mkdirSync(join(root, 'docs/design'), { recursive: true });
    mkdirSync(join(root, 'adr'));
    writeFileSync(join(root, 'docs/design/x.md'), PAGE);
    writeFileSync(join(root, 'adr/0001-a.md'), adr('A', 'accepted'));
    writeFileSync(join(root, 'adr/0002-b.md'), adr('B', 'superseded'));
});
afterAll(() => rmSync(root, { recursive: true, force: true }));

/** The node `:name[value]` becomes on `page`. */
const render = (name, value, page = 'design/y.md') => {
    const tree = {
        type: 'root',
        children: [
            {
                type: 'textDirective',
                name,
                children: [{ type: 'text', value }],
            },
        ],
    };
    const contentDir = join(root, 'docs');
    remarkReferences({ contentDir, root })(tree, {
        path: join(contentDir, page),
    });
    return tree.children[0];
};

describe('references', () => {
    it('links a rule and carries its text', () => {
        expect(render('rule', 'design/x#K1')).toMatchObject({
            url: '/design/x/#k1',
            title: 'Every album has a key.',
            children: [],
        });
        expect(render('rule', 'K1', 'design/x.md').url).toBe('#k1');
    });

    it('names an ADR, and says when it no longer stands', () => {
        const link = (value) => {
            const { title, url, children, data } = render('adr', value);
            return [
                url.split('/').at(-1),
                title,
                children[0].value,
                data.hProperties.dataStatus,
            ];
        };
        expect(link('0001')).toEqual([
            '0001-a.md',
            'A',
            'ADR-0001',
            'accepted',
        ]);
        expect(link('0002')).toEqual([
            '0002-b.md',
            'B (superseded)',
            'ADR-0002 (superseded)',
            'superseded',
        ]);
    });

    it.each([
        ['rule', 'design/x#K2', /names no rule/],
        ['rule', 'design/gone#K1', /names no rule/],
        ['rule', 'k1', /is not a label/],
        ['adr', '0009', /names no file/],
    ])('fails the build on :%s[%s]', (name, value, message) => {
        expect(() => render(name, value)).toThrow(message);
    });

    it('leaves other directives alone', () => {
        expect(render('source', 'X').type).toBe('textDirective');
    });

    it('cuts a long rule at a word', () => {
        const cut = plainText('word '.repeat(100));
        expect(cut.length).toBeLessThan(290);
        expect(cut).toMatch(/word …$/);
    });
});

describe('reading citations', () => {
    it('finds them in prose and not in code', () => {
        expect(
            refsOf(
                'a :rule[K1] `:rule[K2]`\n\n```\n:adr[0001]\n```\n:adr[0002]\n',
            ),
        ).toEqual([
            { kind: 'rule', value: 'K1', line: 1 },
            { kind: 'adr', value: '0002', line: 6 },
        ]);
        expect(parseRuleRef('design/a/b#K1.2', 'design/x')).toEqual({
            page: 'design/a/b',
            label: 'K1.2',
        });
    });

    it.each([
        ['a bare label', 'as K1 says', ':rule[K1]'],
        ['a link to a rule', '[](/design/z/#c4)', ':rule[design/z#C4]'],
        ['a bare ADR', 'see ADR-0001', ':adr[0001]'],
        ['a linked ADR', '[ADR-0001](https://x.test/a)', ':adr[0001]'],
    ])('refuses %s', (_name, prose, wanted) => {
        expect(looseRefs(`${PAGE}\n${prose}\n`).map((f) => f.message)).toEqual([
            `write ${wanted}`,
        ]);
    });

    it('does not take a rule, a citation, code or another word for one', () => {
        expect(
            looseRefs(
                `${PAGE}\n:rule[K1] \`K1\` K9 K1-x [](/design/z/#keys)\n`,
            ),
        ).toEqual([]);
    });
});

describe('decision records', () => {
    it('reads this repository', () => {
        const all = adrs(join(import.meta.dirname, '../../..'));
        expect(all.get('0041')).toMatchObject({ status: 'accepted' });
    });
    it('refuses one without a status', () => {
        expect(() => parseAdr('# ADR-0001 — A\n', 'adr/x.md')).toThrow(
            /no known Status/,
        );
    });
});
