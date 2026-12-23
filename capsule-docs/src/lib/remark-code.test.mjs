// What a page shows of the code: `:source`, `::source`, test names, and the
// background box.
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterAll, beforeAll, describe, expect, it, vi } from 'vitest';
import { embedsOf } from '../../scripts/lib/rust-items.mjs';
import { testNamesOf, testResolver } from '../../scripts/lib/test-names.mjs';
import remarkBackground from './remark-background.mjs';
import remarkKeyTree from './remark-key-tree.mjs';
import remarkSize from './remark-size.mjs';
import remarkSource from './remark-source.mjs';
import remarkTestNames from './remark-test-names.mjs';
import { watchSourceRefs } from './source-popover.mjs';

let root;
beforeAll(() => {
    root = mkdtempSync(join(tmpdir(), 'capsule-code-'));
    for (const dir of ['a/x', 'b/x'])
        mkdirSync(join(root, dir), { recursive: true });
    writeFileSync(join(root, 'a/x/tests.rs'), 'fn both() {}\nfn one() {}\n');
    writeFileSync(join(root, 'b/x/tests.rs'), 'fn both() {}\n');
    writeFileSync(
        join(root, 'a/lib.rs'),
        '\npub struct Core;\nconst A: usize = 1184;\npub const B: usize = A + 32;\npub struct Key([u8; 32]);\n',
    );
});
afterAll(() => rmSync(root, { recursive: true, force: true }));

const text = (value) => ({ type: 'text', value });
const paragraph = (...children) => ({ type: 'paragraph', children });
const run = (plugin, ...children) => {
    const tree = { type: 'root', children };
    plugin({ root })(tree, { path: 'page.md' });
    return tree.children;
};

describe('test names', () => {
    it('finds a test by the end of its path', () => {
        const resolve = testResolver(root);
        expect(resolve('x/tests.rs::one')).toEqual({
            file: 'a/x/tests.rs',
            line: 2,
            test: 'one',
        });
        expect(resolve('b/x/tests.rs::both')).toMatchObject({
            file: 'b/x/tests.rs',
        });
        expect(resolve('x/tests.rs::both').error).toMatch(/more of its path/);
        expect(resolve('x/tests.rs::gone').error).toMatch(/names no test/);
        expect(resolve('capsule_core::crypto')).toBeUndefined();
    });

    it('shows the name and keeps the path', () => {
        const [{ children }] = run(
            remarkTestNames,
            paragraph({ type: 'inlineCode', value: 'x/tests.rs::one' }),
        );
        expect(children[0]).toMatchObject({
            title: 'a/x/tests.rs::one',
            children: [{ children: [{ value: 'one' }] }],
        });
        expect(children[0].url).toMatch(/a\/x\/tests\.rs#L2$/);
        expect(testNamesOf('\n`x/tests.rs::one`')).toEqual([
            { name: 'x/tests.rs::one', line: 2 },
        ]);
    });
});

describe(':source', () => {
    const inline = (symbol) => ({
        type: 'textDirective',
        name: 'source',
        attributes: { file: 'a/lib.rs' },
        children: [text(symbol)],
    });

    it('opens one panel an item, from any number of buttons', () => {
        const [sentence, ...panels] = run(
            remarkSource,
            paragraph(inline('Core'), inline('Core')),
        );
        expect(panels).toHaveLength(1);
        const { id, popover } = panels[0].data.hProperties;
        expect(popover).toBe('auto');
        for (const button of sentence.children)
            expect(button.data.hProperties.popoverTarget).toBe(id);
        expect(panels[0].children[1].value).toBe('pub struct Core;');
    });

    it('fails on an item that is gone, and is read by the check', () => {
        expect(() => run(remarkSource, paragraph(inline('Gone')))).toThrow(
            /not there/,
        );
        expect(embedsOf('\na :source[Core]{file="a/lib.rs"} b')).toEqual([
            { file: 'a/lib.rs', symbol: 'Core', line: 2 },
        ]);
    });
});

describe(':size', () => {
    const size = (symbol, attributes = {}) => ({
        type: 'textDirective',
        name: 'size',
        attributes: { file: 'a/lib.rs', ...attributes },
        children: [text(symbol)],
    });
    const shown = (...args) =>
        run(remarkSize, paragraph(size(...args)))[0].children[0].value;

    it('adds up constants, reads an array, and multiplies', () => {
        expect(shown('B')).toBe('1,216 bytes');
        expect(shown('Key')).toBe('32 bytes');
        expect(shown('Key', { times: '2' })).toBe('64 bytes');
    });

    it('fails on what has no size, and is read by the check', () => {
        expect(() => shown('Core')).toThrow(/cannot read Core/);
        expect(embedsOf('a :size[B]{file="a/lib.rs"} b')).toEqual([
            { file: 'a/lib.rs', symbol: 'B', line: 1 },
        ]);
    });
});

describe(':::key-tree', () => {
    it('opens an entry over its text and hangs its children below', () => {
        const child = {
            type: 'list',
            children: [
                { type: 'listItem', children: [paragraph(text('Child'))] },
            ],
        };
        const [tree] = run(remarkKeyTree, {
            type: 'containerDirective',
            name: 'key-tree',
            children: [
                {
                    type: 'list',
                    children: [
                        {
                            type: 'listItem',
                            children: [
                                paragraph(text('Root')),
                                paragraph(text('More')),
                                child,
                            ],
                        },
                    ],
                },
            ],
        });
        const [entry, below] = tree.children[0].children[0].children;
        expect(entry.data.hName).toBe('details');
        expect(entry.children[0].data.hName).toBe('summary');
        expect(entry.children[1]).toEqual(paragraph(text('More')));
        expect(below.children[0].children[0].data.hName).toBe('details');
    });
});

describe(':::background', () => {
    it('folds under its title', () => {
        const [box] = run(remarkBackground, {
            type: 'containerDirective',
            name: 'background',
            children: [
                { ...paragraph(text('Low-S')), data: { directiveLabel: true } },
                paragraph(text('Body')),
            ],
        });
        expect(box.data.hName).toBe('details');
        expect(box.children[0].data).toEqual({ hName: 'summary' });
    });
    it('needs a title', () => {
        expect(() =>
            run(remarkBackground, {
                type: 'containerDirective',
                name: 'background',
                children: [paragraph(text('Body'))],
            }),
        ).toThrow(/:::background\[Title\]/);
    });
});

describe('a resting pointer', () => {
    /** A document with one button and its panel. */
    function stage() {
        const listeners = {};
        const panel = {
            open: false,
            matches: () => panel.open,
            showPopover: () => {
                panel.open = true;
            },
            hidePopover: () => {
                panel.open = false;
            },
            contains: (node) => node === panel,
        };
        const button = {
            closest: () => button,
            getAttribute: () => 'source-1',
        };
        watchSourceRefs({
            addEventListener: (name, run) => {
                listeners[name] = run;
            },
            getElementById: () => panel,
        });
        const over = (target, pointerType = 'mouse') => {
            listeners.pointerover({ target, pointerType });
            vi.runAllTimers();
        };
        return { panel, button, over, click: listeners.click };
    }

    it('opens the panel, keeps it while inside, and closes it after', () => {
        vi.useFakeTimers();
        const { panel, button, over } = stage();
        over(button);
        expect(panel.open).toBe(true);
        over(panel);
        expect(panel.open).toBe(true);
        over({});
        expect(panel.open).toBe(false);
        over(button, 'touch');
        expect(panel.open).toBe(false);
        vi.useRealTimers();
    });

    it('leaves a clicked panel open', () => {
        vi.useFakeTimers();
        const { panel, button, over, click } = stage();
        over(button);
        const preventDefault = vi.fn();
        click({ target: button, preventDefault });
        expect(preventDefault).toHaveBeenCalled();
        over({});
        expect(panel.open).toBe(true);
        vi.useRealTimers();
    });
});
