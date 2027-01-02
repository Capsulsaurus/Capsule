/**
 * The `/reference/` page table — the one place the reference section's shape is decided.
 *
 * `design/developer-docs.md` requires the `Reference` sidebar to be hand-curated, "in the
 * same style as `Design` and for the same reason: generated pages must not be allowed to
 * determine navigation order". Autogenerating it from the emitted directory would order
 * pages by filename, which is a fact about slugs rather than a decision about reading
 * order.
 *
 * Hand-curated does not have to mean written twice. Both `gen-reference.mjs` and
 * `astro.config.mjs` import this file: the generator buckets the description artifacts into
 * these pages, the config builds the sidebar from the same list. Editing the order here
 * moves the page and its navigation entry together, and a group that has navigation but no
 * page — or a page nothing links to — is not expressible.
 *
 * This module is deliberately data plus two pure functions, with no `node:` imports, so the
 * Astro config can import it in the browser-facing build without dragging filesystem code
 * along.
 */

/**
 * A generated page.
 *
 * @typedef {object} ReferencePage
 * @property {string} slug Last path segment of the route, and the emitted file's basename.
 * @property {string} label Sidebar label and page title.
 * @property {string} description Frontmatter description, shown in search results.
 */

/**
 * The CLI pages, in reading order.
 *
 * One page rather than one per command: `capsule` has 16 commands whose help is a sentence
 * each, and sixteen pages of one paragraph would put the whole surface behind sixteen
 * clicks. The command tree is small enough to read end to end.
 *
 * @type {ReferencePage[]}
 */
export const CLI_PAGES = [
    {
        slug: 'commands',
        label: 'Commands',
        description:
            'Every capsule command, argument, and option, generated from the committed command tree.',
    },
];

/**
 * The generated REST page that carries the contract every operation shares — the OpenAPI
 * document's own `info.description` — read before the endpoint families.
 *
 * @type {ReferencePage}
 */
export const API_CONVENTIONS = {
    slug: 'conventions',
    label: 'Conventions',
    description:
        'Protocol negotiation, credentials and the error contract every Capsule endpoint shares.',
};

/**
 * The generated page of the sidecar's fields.
 *
 * @type {ReferencePage}
 */
export const METADATA_PAGE = {
    slug: 'metadata',
    label: 'Metadata Schema',
    description:
        'Every field and value of the metadata sidecar, generated from the Rust types.',
};

/**
 * A generated REST page: one endpoint family, with the path prefixes that belong to it and the
 * pages that design it, as routes.
 *
 * @typedef {ReferencePage & { pathPrefixes: string[], design: string[] }} ApiGroup
 */

/**
 * The REST pages, in reading order — a client's order, not the document's: what version you
 * are talking to, what the server advertises, how to authenticate, then the data plane, then
 * the account surfaces.
 *
 * Grouped by hand, not by the document's tags: a tag has no reading order, and
 * `design/developer-docs.md` forbids generated pages to decide navigation. An operation no
 * group claims fails the build.
 *
 * `design/api-surfaces.md` shows this list as its table of surfaces (`surfaceTable`).
 *
 * @type {ApiGroup[]}
 */
export const API_GROUPS = [
    {
        slug: 'version',
        label: 'Version',
        description:
            'The protocol handshake every client performs before it does anything else.',
        pathPrefixes: ['/v1/version'],
        design: ['/design/versioning/'],
    },
    {
        slug: 'health',
        label: 'Health',
        description:
            'The liveness and readiness probes an orchestrator asks, outside the versioned API.',
        pathPrefixes: ['/livez', '/readyz'],
        design: ['/guides/self-hosting/#container-image'],
    },
    {
        slug: 'well-known',
        label: 'Server discovery',
        description:
            'What a server publishes about itself: attestation keys, capabilities, deprecations, and revoked tokens.',
        pathPrefixes: ['/.well-known/capsule/'],
        design: ['/design/authentication/'],
    },
    {
        slug: 'auth',
        label: 'Authentication and devices',
        description:
            'Registration, sign-in, the second factor, session and device management, and key escrow.',
        pathPrefixes: ['/v1/auth/'],
        design: [
            '/design/authentication/',
            '/design/oidc/',
            '/design/sessions/',
            '/design/device-enrollment/',
        ],
    },
    {
        slug: 'upload',
        label: 'Upload',
        description:
            'The resumable, encrypted upload protocol: open a session, drive it, and read its receipt.',
        pathPrefixes: ['/v1/upload'],
        design: ['/design/transfer/upload/'],
    },
    {
        slug: 'albums',
        label: 'Albums and lifecycle writes',
        description:
            'Album creation, the lifecycle write surface, and the membership upgrade handshake.',
        pathPrefixes: ['/v1/albums'],
        design: [
            '/design/authorization/#the-lifecycle-write-surface',
            '/design/cryptography/mls/',
        ],
    },
    {
        slug: 'sync',
        label: 'Sync and blob fetch',
        description:
            'The change feed a client drains after a cursor, and the range-capable blob endpoint it fetches from.',
        pathPrefixes: ['/v1/sync', '/v1/blob/'],
        design: ['/design/sync/', '/design/transfer/download/'],
    },
    {
        slug: 'storage',
        label: 'Storage verification',
        description:
            'Proving the server still holds what it said it held, and the receipts that attest to it.',
        pathPrefixes: ['/v1/storage/', '/v1/assets/'],
        design: ['/design/transfer/durability/'],
    },
    {
        slug: 'shares',
        label: 'Share links',
        description:
            'Issuing, listing, and revoking share links, and the unauthenticated surface that serves one.',
        pathPrefixes: ['/v1/shares', '/s/'],
        design: ['/design/share-links/'],
    },
    {
        slug: 'drops',
        label: 'Guest drops',
        description:
            'Guest upload links, the unauthenticated drop surface, and the owner-side inbox and adoption.',
        pathPrefixes: ['/v1/drops', '/d/'],
        design: ['/design/web-upload/'],
    },
    {
        slug: 'quota',
        label: 'Quota',
        description: 'What the account has used, and what it is allowed.',
        pathPrefixes: ['/v1/quota'],
        design: ['/design/quota/'],
    },
    {
        slug: 'moderation',
        label: 'Moderation',
        description:
            "The account's own moderation record, in order, and the accounts it blocks.",
        pathPrefixes: ['/v1/moderation/'],
        design: ['/design/moderation/'],
    },
    {
        slug: 'federation',
        label: 'Federation',
        description:
            'Server-to-server: refreshing a capability a peer holds, and receiving a ' +
            'moderation report from one.',
        pathPrefixes: ['/v1/federation/'],
        design: ['/design/federation/', '/design/federation/pull/'],
    },
];

/**
 * An SDK page: one language a Capsule client can be written in.
 *
 * `artifact` names the committed surface dump the page is generated from. `null` marks the
 * one hand-written page in the section — `/reference/sdk/rust/` — which
 * `design/developer-docs.md` keeps as a Starlight narrative linking into rustdoc, because the
 * Rust surface's item-level reference is rustdoc itself and rustdoc is never committed.
 *
 * @typedef {ReferencePage & { artifact: 'bindings' | 'wasm' | null, language?: 'swift' | 'kotlin' }} SdkPage
 */

/**
 * The SDK pages, in reading order: the crate every other surface wraps, the two native
 * binding languages in platform-tier order (iOS stabilizes first), then the browser.
 *
 * @type {SdkPage[]}
 */
export const SDK_PAGES = [
    {
        slug: 'rust',
        label: 'Rust',
        description:
            'capsule-sdk, the Rust crate every Capsule client is built on, and where its item-level reference lives.',
        artifact: null,
    },
    {
        slug: 'swift',
        label: 'Swift',
        description:
            'The capsule_sdk uniffi surface the Apple clients drive, generated from the committed binding dump.',
        artifact: 'bindings',
        language: 'swift',
    },
    {
        slug: 'kotlin',
        label: 'Kotlin',
        description:
            'The capsule_sdk uniffi surface the Android client drives, generated from the committed binding dump.',
        artifact: 'bindings',
        language: 'kotlin',
    },
    {
        slug: 'wasm',
        label: 'Browser (WASM)',
        description:
            'The capsule-wasm surface the read-only web client imports, generated from the committed declaration digest.',
        artifact: 'wasm',
    },
];

/**
 * The group a path belongs to, by longest matching prefix, or `null` when none matches.
 *
 * Longest-prefix rather than first-match so the table's *reading* order and its *matching*
 * order are independent. First-match would make adding a narrower group — `/v1/auth/totp/`
 * under `/v1/auth/` — silently depend on placing it above the broader one, which is a trap
 * a reader reordering the table for navigation reasons would spring without noticing.
 *
 * @param {string} path An OpenAPI path template, e.g. `/v1/albums/{album_id}/ops`.
 * @returns {ApiGroup | null}
 */
export function groupForPath(path) {
    let best = null;
    let bestLength = -1;
    for (const group of API_GROUPS) {
        for (const prefix of group.pathPrefixes) {
            if (path.startsWith(prefix) && prefix.length > bestLength) {
                best = group;
                bestLength = prefix.length;
            }
        }
    }
    return best;
}

/**
 * The surfaces as a Markdown table: each group's page, what it covers, and the pages that
 * design it.
 *
 * @returns {string}
 */
export function surfaceTable() {
    const row = (...cells) => `| ${cells.join(' | ')} |`;
    return [
        row('Operations', 'What it covers', 'Design'),
        row('---', '---', '---'),
        ...API_GROUPS.map(({ slug, description, design }) =>
            row(
                `[](/reference/api/${slug}/)`,
                description,
                design.map((route) => `[](${route})`).join(', '),
            ),
        ),
    ].join('\n');
}

/**
 * Sidebar items for the `Reference` group, in the order they are read.
 *
 * Returns Starlight sidebar entries: the section overview first, then one nested group per
 * surface whose own overview leads its generated pages.
 *
 * @returns {Array<{ slug: string } | { label: string, items: Array<{ slug: string }> }>}
 */
export function referenceSidebar() {
    return [
        { slug: 'reference' },
        {
            label: 'CLI',
            items: [
                { slug: 'reference/cli' },
                ...CLI_PAGES.map((page) => ({
                    slug: `reference/cli/${page.slug}`,
                })),
            ],
        },
        {
            label: 'REST API',
            items: [
                { slug: 'reference/api' },
                { slug: `reference/api/${API_CONVENTIONS.slug}` },
                ...API_GROUPS.map((group) => ({
                    slug: `reference/api/${group.slug}`,
                })),
            ],
        },
        { slug: `reference/${METADATA_PAGE.slug}` },
        {
            label: 'SDK',
            items: [
                { slug: 'reference/sdk' },
                ...SDK_PAGES.map((page) => ({
                    slug: `reference/sdk/${page.slug}`,
                })),
            ],
        },
    ];
}
