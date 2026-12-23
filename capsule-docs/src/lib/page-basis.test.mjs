import { expect, test } from 'vitest';
import { pageAudit, parseAudit, stampAudit } from './page-audit.mjs';
import { pageBasis } from './page-basis.mjs';

const AT = {
    commit: 'ba223935c7f6424681953906c7cba931c3765bca',
    date: '2026-11-20',
};
const page = (rule, prose = 'Why.') =>
    `---\ntitle: A\naudit: none\n---\n\n${prose}\n\n:::rules[R]{complete}\n\nK1. ${rule}\n\n:::\n`;
const row = (slug, needs, owns = []) => ({
    slug,
    subsystem: 'low/a',
    owns,
    needs,
});
const PAGES = [row('design/a', ['design/b']), row('design/b', [])];
const basis = (b, pages = PAGES) => pageBasis('design/a', () => page(b), pages);

test('changes with a needed page, and with the row itself', () => {
    expect(basis('one')).toBe(basis('one'));
    expect(basis('one')).not.toBe(basis('two'));
    expect(basis('one')).not.toBe(
        basis('one', [row('design/a', ['design/b'], ['X']), PAGES[1]]),
    );
});

test('ignores the prose of a needed page: only its rules bind', () => {
    const reworded = pageBasis(
        'design/a',
        () => page('one', 'Said better.'),
        PAGES,
    );
    expect(reworded).toBe(basis('one'));
});

test('ignores where a link in a needed rule leads', () => {
    expect(basis('See [](/design/x/#old).')).toBe(basis('See [](/design/y/).'));
    expect(basis('See [](/design/x/).')).not.toBe(
        basis('Never [](/design/x/).'),
    );
});

test('ignores the audit stamp of a needed page', () => {
    const stamped = stampAudit(page('one'), AT);
    expect(pageBasis('design/a', () => stamped, PAGES)).toBe(basis('one'));
});

test('is absent while the needs are unread or the page is unmapped', () => {
    expect(pageBasis('design/a', () => '', [row('design/a', null)])).toBe(
        undefined,
    );
    expect(pageBasis('guides/x', () => '', PAGES)).toBe(undefined);
});

test('a stamped page becomes outdated when its basis changes', () => {
    const stamped = stampAudit(page('A'), { ...AT, basis: basis('one') });
    expect(parseAudit(stamped)).toMatchObject({ basis: basis('one') });
    const status = (now) => pageAudit(stamped, 'a', () => now).status;
    expect(status(basis('one'))).toBe('audited');
    expect(status(basis('two'))).toBe('outdated');
    expect(status(undefined)).toBe('outdated');
});

test('a stamp without a basis is judged by its own text alone', () => {
    const stamped = stampAudit(page('A'), AT);
    expect(pageAudit(stamped, 'a', () => basis('two')).status).toBe('audited');
});
