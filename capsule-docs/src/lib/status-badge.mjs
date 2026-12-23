// The single mapping from a page's computed audit status (see
// src/lib/page-audit.mjs) to the badge that shows it. The page title and the
// sidebar both read it, so the two can never disagree.

/** @typedef {import('./page-audit.mjs').AuditStatus} AuditStatus */
/** @typedef {import('./page-maturity.mjs').Maturity} Maturity */
/** @typedef {{ text: string, variant: 'success' | 'caution' | 'note' | 'danger' }} StatusBadge */

/** @type {Record<AuditStatus | Maturity, StatusBadge>} */
const TITLE_BADGES = {
    audited: { text: 'Audited', variant: 'success' },
    outdated: { text: 'Requires re-audit', variant: 'caution' },
    review: { text: 'Requires review', variant: 'note' },
    unaudited: { text: 'Unaudited', variant: 'caution' },
    tentative: { text: 'Tentative', variant: 'note' },
    draft: { text: 'Draft', variant: 'danger' },
};

/** @type {Record<AuditStatus | Maturity, StatusBadge | undefined>} */
const NAV_BADGES = {
    audited: undefined,
    outdated: { text: 'Re-audit', variant: 'caution' },
    review: { text: 'Review', variant: 'note' },
    unaudited: { text: 'Unaudited', variant: 'caution' },
    tentative: { text: 'Tentative', variant: 'note' },
    draft: { text: 'Draft', variant: 'danger' },
};

/**
 * @param {Record<string, StatusBadge | undefined>} badges
 * @param {string | undefined} status
 */
const lookup = (badges, status) => {
    const badge =
        status !== undefined && Object.hasOwn(badges, status)
            ? badges[status]
            : undefined;
    return badge ? { ...badge } : undefined;
};

/**
 * Badge for the page title: every computed status is shown.
 *
 * @param {string | undefined} status
 * @returns {StatusBadge | undefined}
 */
export function titleBadge(status) {
    return lookup(TITLE_BADGES, status);
}

/**
 * Badge for navigation: every status but `audited` is shown, so a
 * reader scanning the sidebar sees exactly the pages that still need an audit.
 *
 * @param {string | undefined} status
 * @returns {StatusBadge | undefined}
 */
export function navBadge(status) {
    return lookup(NAV_BADGES, status);
}
