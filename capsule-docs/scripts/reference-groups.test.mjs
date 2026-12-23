import { readFileSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { expect, test } from 'vitest';
import { surfaceTable } from './reference-groups.mjs';

const PAGE = resolve(
    import.meta.dirname,
    '../src/content/docs/design/api-surfaces.md',
);
const BLOCK = /(<!-- map:start -->\n)[\s\S]*?(<!-- map:end -->)/;
// Table padding is the formatter's business, not the generator's.
const cells = (text) => text.replace(/ *\| */g, '|').replace(/-{3,}/g, '---');

// UPDATE_MAP=1 rewrites the table from the groups.
test('the surface table on the API surfaces page is the group list', () => {
    const page = readFileSync(PAGE, 'utf8');
    const table = surfaceTable();
    if (process.env.UPDATE_MAP) {
        const fill = (_, a, b) => `${a}\n${table}\n\n${b}`;
        writeFileSync(PAGE, page.replace(BLOCK, fill));
        return;
    }
    expect(cells(BLOCK.exec(page)?.[0] ?? '')).toBe(
        cells(`<!-- map:start -->\n\n${table}\n\n<!-- map:end -->`),
    );
});
