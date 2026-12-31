// The docs map: the one declaration of how the design and development pages
// relate. Everything derived from it (the sidebar, the page map, the owner
// table, "required by", affected pages) is computed by docs-graph.mjs and never
// written down. Pure data, no imports: the Astro config and the docs-truth
// checks, which install nothing, both read it.
//
// - A component is a directory of the repository, or a contract, assurance or
//   process that no single directory owns. `rank` orders them: a page may only
//   need pages of the same or a lower rank.
// - A subsystem is a group of pages. Which code a page answers to is in its own
//   frontmatter (`governs`), not here.
// - A page belongs to exactly one subsystem. `owns` names the subjects it is
//   the single source of truth for. `needs` lists the pages whose contract it
//   relies on: `null` until someone has read the page to find out, `[]` for
//   none. Body links are navigation, not dependency.
//
// Array order is reading order.

/**
 * @typedef {object} Component
 * @property {string} id
 * @property {string} label
 * @property {number} rank
 * @property {string[]} dirs Repository directories it owns.
 * @property {'repo' | 'contract' | 'assurance' | 'process'} kind
 */
/**
 * @typedef {object} Subsystem
 * @property {string} id `<component>/<name>`.
 * @property {string} label
 */
/**
 * @typedef {object} Page
 * @property {string} slug
 * @property {string} subsystem
 * @property {string[]} owns
 * @property {string[] | null} needs
 */

/** @type {Component[]} */
export const COMPONENTS = [
    {
        id: 'foundations',
        label: 'Foundations',
        kind: 'contract',
        rank: 0,
        dirs: [],
    },
    {
        id: 'core',
        label: 'Core',
        kind: 'repo',
        rank: 1,
        dirs: ['capsule-core'],
    },
    {
        id: 'i18n',
        label: 'Localization',
        kind: 'repo',
        rank: 1,
        dirs: ['capsule-i18n'],
    },
    {
        id: 'protocol',
        label: 'Protocol',
        kind: 'contract',
        rank: 2,
        dirs: [],
    },
    {
        id: 'library',
        label: 'Library',
        kind: 'repo',
        rank: 3,
        dirs: ['capsule-library', 'ptpip-rs'],
    },
    {
        id: 'server',
        label: 'Server',
        kind: 'repo',
        rank: 3,
        dirs: ['capsule-server'],
    },
    { id: 'sdk', label: 'SDK', kind: 'repo', rank: 4, dirs: ['capsule-sdk'] },
    {
        id: 'apps',
        label: 'Clients',
        kind: 'repo',
        rank: 6,
        dirs: ['capsule-app', 'capsule-cli', 'capsule-desktop'],
    },
    {
        id: 'assurance',
        label: 'Threat Model',
        kind: 'assurance',
        rank: 7,
        dirs: [],
    },
    {
        id: 'process',
        label: 'Process',
        kind: 'process',
        rank: 7,
        dirs: [],
    },
];

/** @type {Subsystem[]} */
export const SUBSYSTEMS = [
    { id: 'foundations/rules', label: 'Foundations' },
    { id: 'core/crypto', label: 'Cryptography' },
    { id: 'core/metadata', label: 'Metadata' },
    { id: 'core/media', label: 'Media' },
    { id: 'core/intelligence', label: 'Intelligence & Alerts' },
    { id: 'i18n/catalog', label: 'Localization' },
    { id: 'protocol/api', label: 'API & Networking' },
    { id: 'protocol/identity', label: 'Identity' },
    { id: 'protocol/transfer', label: 'Transfer & Sync' },
    { id: 'protocol/sharing', label: 'Sharing' },
    { id: 'protocol/federation', label: 'Federation' },
    { id: 'library/storage', label: 'Local Storage' },
    { id: 'library/import-export', label: 'Import & Export' },
    { id: 'library/lifecycle', label: 'Organization & Recovery' },
    { id: 'server/storage', label: 'Server Storage' },
    { id: 'server/access', label: 'Server Access' },
    { id: 'server/governance', label: 'Moderation' },
    { id: 'server/runtime', label: 'Server Runtime' },
    { id: 'sdk/network', label: 'Network Path' },
    { id: 'sdk/peering', label: 'Peering' },
    { id: 'apps/shared', label: 'Client Standards' },
    { id: 'apps/platform', label: 'Platforms' },
    { id: 'assurance/threat-model', label: 'Threat Model' },
    { id: 'process/quality', label: 'Quality' },
    { id: 'process/workflow', label: 'Workflow' },
];

/** @type {(slug: string, subsystem: string, owns?: string[], needs?: string[] | null) => Page} */
const page = (slug, subsystem, owns = [], needs = null) => ({
    slug,
    subsystem,
    owns,
    needs,
});
const D = (/** @type {string} */ name) => `design/${name}`;

/** @type {Page[]} */
export const PAGES = [
    page('design', 'foundations/rules'),
    page(D('principles'), 'foundations/rules', ['Principles'], []),
    page(
        D('versioning'),
        'foundations/rules',
        ['System invariants', 'Album protocol version pinning'],
        ['design/principles'],
    ),
    page(
        D('licensing'),
        'foundations/rules',
        ['Outbound licence', 'Dependency-licence policy'],
        [],
    ),
    page(D('foundations/version-registry'), 'foundations/rules', [
        'Version schemes',
    ]),
    page('development/components', 'foundations/rules', [
        'Component dependencies',
    ]),

    page(D('core'), 'core/crypto'),
    page(D('cryptography'), 'core/crypto'),
    page(
        D('cryptography/primitives'),
        'core/crypto',
        ['Cryptographic primitives', 'Constructions', 'Version identifiers'],
        ['design/versioning'],
    ),
    page(
        D('cryptography/keys'),
        'core/crypto',
        ['Key hierarchy', 'Account roots and recovery'],
        ['design/cryptography/primitives', 'design/versioning'],
    ),
    page(
        D('cryptography/devices'),
        'core/crypto',
        ['Device keys', 'Device directory', 'Safety codes'],
        ['design/cryptography/primitives', 'design/cryptography/keys'],
    ),
    page(
        D('cryptography/album-keys'),
        'core/crypto',
        ['Album keys', 'Key delivery', 'Rotation'],
        [
            'design/cryptography/primitives',
            'design/cryptography/keys',
            'design/cryptography/devices',
        ],
    ),
    page(
        D('cryptography/write-authorization'),
        'core/crypto',
        ['Write authorization'],
        [
            'design/cryptography/primitives',
            'design/cryptography/devices',
            'design/cryptography/album-keys',
        ],
    ),
    page(D('cryptography/encryption'), 'core/crypto', [
        'Asset and metadata encryption',
    ]),
    page(
        D('cryptography/mls'),
        'core/crypto',
        ['MLS membership', 'Ciphersuite binding'],
        [
            'design/cryptography/primitives',
            'design/cryptography/keys',
            'design/cryptography/encryption',
            'design/versioning',
        ],
    ),
    page(
        D('cryptography/comments'),
        'core/crypto',
        ['Comments'],
        ['design/cryptography/encryption', 'design/cryptography/mls'],
    ),
    page(
        D('cryptography/provenance'),
        'core/crypto',
        ['Provenance chains', 'Signed manifests'],
        [
            'design/cryptography/primitives',
            'design/cryptography/keys',
            'design/cryptography/encryption',
        ],
    ),
    page(D('core/crypto/envelopes'), 'core/crypto', ['Key envelopes']),
    page(
        D('core/crypto/payloads'),
        'core/crypto',
        ['Payload inventory', 'Plaintext release'],
        ['design/cryptography/encryption'],
    ),
    page(D('core/crypto/signature-coverage'), 'core/crypto', [
        'Signature coverage',
    ]),
    page(
        D('mls-resilience'),
        'core/crypto',
        ['MLS resilience'],
        [
            'design/cryptography/mls',
            'design/cryptography/keys',
            'design/versioning',
        ],
    ),
    page(
        D('metadata'),
        'core/metadata',
        ['CRDTs', 'Identifiers', 'Geolocation', 'Sidecar schema'],
        [
            'design/versioning',
            'design/cryptography/primitives',
            'design/cryptography/keys',
            'design/cryptography/provenance',
        ],
    ),
    page(
        D('metadata/merge'),
        'core/metadata',
        ['Merge rules', 'Register order'],
        ['design/metadata', 'design/cryptography/provenance'],
    ),
    page(
        D('metadata/privacy'),
        'core/metadata',
        ['Export stripping', 'Coarse location'],
        ['design/metadata'],
    ),
    page(
        D('metadata/settings'),
        'core/metadata',
        ['Library settings document'],
        null,
    ),
    page(
        D('thumbnails'),
        'core/media',
        ['LQIP', 'Thumbnail and preview formats'],
        [
            'design/metadata',
            'design/cryptography/provenance',
            'design/licensing',
        ],
    ),
    page(D('core/media/derivative-versions'), 'core/media', [
        'Derivative generator versions',
        'Re-optimisation policy',
    ]),
    page(D('core/media/jxl-archival-research'), 'core/media', []),
    page(
        D('ai'),
        'core/intelligence',
        [
            'Engine integration',
            'Pinned model releases',
            'Model identities',
            'Embedding provenance',
        ],
        [
            'design/metadata',
            'design/cryptography/provenance',
            'design/licensing',
        ],
    ),
    page(
        D('notifications'),
        'core/intelligence',
        ['Alerts', 'Delivery', 'Wake tier'],
        ['design/principles', 'design/i18n'],
    ),
    page(
        D('i18n'),
        'i18n/catalog',
        ['Catalogs', 'Locale resolution', 'Error codes'],
        [],
    ),

    page(D('protocol'), 'protocol/api'),
    page(
        D('api-surfaces'),
        'protocol/api',
        ['API surface to transport map'],
        ['design/versioning', 'design/i18n'],
    ),
    page(
        D('networking'),
        'protocol/api',
        ['Transport security'],
        ['design/versioning', 'design/api-surfaces'],
    ),
    page(
        D('networking-admission'),
        'protocol/api',
        ['Connection classes', 'Admission'],
        ['design/networking'],
    ),
    page(
        D('networking-adverse'),
        'protocol/api',
        ['Retry classes', 'Server advice'],
        ['design/networking'],
    ),
    page('development/api-practices', 'protocol/api'),
    page(
        D('authentication'),
        'protocol/identity',
        ['Identity binding', 'Auth flow'],
        [
            'design/cryptography/keys',
            'design/cryptography/primitives',
            'design/metadata',
            'design/networking',
        ],
    ),
    page(
        D('oidc'),
        'protocol/identity',
        ['OIDC sign-in'],
        ['design/authentication', 'design/networking'],
    ),
    page(
        D('sessions'),
        'protocol/identity',
        ['Tokens'],
        ['design/authentication', 'design/cryptography/primitives'],
    ),
    page(
        D('cohorts'),
        'protocol/identity',
        ['Device cohorts'],
        ['design/authentication', 'design/metadata'],
    ),
    page(
        D('device-enrollment'),
        'protocol/identity',
        ['Device enrollment'],
        [
            'design/cryptography/primitives',
            'design/cryptography/keys',
            'design/cryptography/mls',
            'design/authentication',
        ],
    ),
    page(D('protocol/identity/sponsored-accounts'), 'protocol/identity', [
        'Sponsored account provisioning',
    ]),
    page(
        D('transfer'),
        'protocol/transfer',
        ['Transfer failure model'],
        [
            'design/versioning',
            'design/principles',
            'design/cryptography/primitives',
            'design/cryptography/keys',
            'design/cryptography/encryption',
            'design/networking',
        ],
    ),
    page(
        D('transfer/upload'),
        'protocol/transfer',
        ['Upload protocol'],
        [
            'design/transfer',
            'design/cryptography/encryption',
            'design/cryptography/primitives',
            'design/cryptography/provenance',
            'design/cryptography/keys',
            'design/metadata',
            'design/thumbnails',
            'design/networking',
            'design/versioning',
            'design/i18n',
        ],
    ),
    page(
        D('transfer/upload-client'),
        'protocol/transfer',
        ['Upload client'],
        ['design/transfer/upload'],
    ),
    page(
        D('transfer/download'),
        'protocol/transfer',
        ['Download'],
        [
            'design/transfer',
            'design/cryptography/encryption',
            'design/thumbnails',
            'design/networking',
        ],
    ),
    page(
        D('transfer/scheduler'),
        'protocol/transfer',
        ['Transfer scheduler'],
        null,
    ),
    page(
        D('transfer/durability'),
        'protocol/transfer',
        ['Storage durability', 'Verify-before-destroy'],
        [
            'design/transfer',
            'design/cryptography/encryption',
            'design/cryptography/keys',
            'design/versioning',
        ],
    ),
    page(D('protocol/transfer/image-latency'), 'protocol/transfer', [
        'Image latency budget',
    ]),
    page(
        D('sync'),
        'protocol/transfer',
        ['Sync feed'],
        [
            'design/transfer',
            'design/cryptography/keys',
            'design/cryptography/provenance',
            'design/cryptography/mls',
            'design/networking',
            'design/notifications',
            'design/authentication',
        ],
    ),
    page(
        D('transfer/auto-sync'),
        'protocol/transfer',
        ['Sync criteria'],
        ['design/sync', 'design/networking-admission'],
    ),
    page(
        D('share-links'),
        'protocol/sharing',
        ['Share links'],
        [
            'design/cryptography/encryption',
            'design/cryptography/keys',
            'design/metadata',
            'design/federation',
        ],
    ),
    page(
        D('web-upload'),
        'protocol/sharing',
        ['Upload links', 'Guest drops'],
        [
            'design/share-links',
            'design/cryptography/encryption',
            'design/cryptography/keys',
            'design/transfer/upload',
        ],
    ),
    page(
        D('federation'),
        'protocol/federation',
        ['Federation trust', 'Capability tokens'],
        [
            'design/cryptography/provenance',
            'design/cryptography/mls',
            'design/authentication',
            'design/sync',
            'design/metadata',
        ],
    ),
    page(
        D('federation/pull'),
        'protocol/federation',
        ['Egress pull'],
        ['design/federation'],
    ),
    page(
        D('federation/albums'),
        'protocol/federation',
        ['Aggregated albums'],
        ['design/federation'],
    ),

    page(D('library'), 'library/storage'),
    page(D('filesystem'), 'library/storage', [], []),
    page(
        D('filesystem/client'),
        'library/storage',
        ['Client filesystem', 'Local index'],
        [
            'design/metadata',
            'design/cryptography/provenance',
            'design/versioning',
            'design/transfer/durability',
            'design/transfer/upload',
            'design/thumbnails',
            'design/networking',
        ],
    ),
    page(
        D('filesystem/maintenance'),
        'library/storage',
        ['Library self-maintenance', 'Atomic-write granularity'],
        [
            'design/filesystem/client',
            'design/metadata',
            'design/cryptography/provenance',
            'design/cryptography/primitives',
            'design/transfer/upload',
            'design/transfer/durability',
        ],
    ),
    page(
        D('local-gallery'),
        'library/storage',
        ['Offline-first requirements'],
        [
            'design/filesystem/client',
            'design/metadata',
            'design/transfer/download',
            'design/networking',
        ],
    ),
    page(
        D('import'),
        'library/import-export',
        [],
        ['design/import/pipeline', 'design/import/camera-import'],
    ),
    page(
        D('import/pipeline'),
        'library/import-export',
        ['Import pipeline'],
        [
            'design/metadata',
            'design/cryptography/provenance',
            'design/transfer/upload',
            'design/transfer/durability',
            'design/thumbnails',
        ],
    ),
    page(
        D('import/camera-import'),
        'library/import-export',
        ['Tethered camera import'],
        ['design/import/pipeline', 'design/transfer/durability'],
    ),
    page(
        D('export'),
        'library/import-export',
        ['Plaintext export', 'Archive format'],
        [
            'design/metadata',
            'design/licensing',
            'design/networking',
            'design/transfer/download',
            'design/thumbnails',
            'design/organization',
        ],
    ),
    page(
        D('backup-recovery'),
        'library/lifecycle',
        ['Backup container', 'Escrow', 'Recovery paths'],
        [
            'design/cryptography/keys',
            'design/cryptography/primitives',
            'design/cryptography/provenance',
            'design/metadata',
            'design/transfer/durability',
            'design/device-enrollment',
            'design/notifications',
        ],
    ),
    page(
        D('organization'),
        'library/lifecycle',
        ['Stacking'],
        [
            'design/metadata',
            'design/cryptography/keys',
            'design/cryptography/mls',
            'design/cryptography/provenance',
            'design/sync',
            'design/filesystem/client',
            'design/versioning',
        ],
    ),
    page(
        D('organization/deletion'),
        'library/lifecycle',
        ['Trash retention'],
        [
            'design/organization',
            'design/cryptography/provenance',
            'design/sync',
        ],
    ),
    page(
        D('organization/smart-albums'),
        'library/lifecycle',
        ['Smart-album predicate'],
        null,
    ),
    page(
        D('search'),
        'library/lifecycle',
        ['Search grammar', 'Search index'],
        [
            'design/organization',
            'design/places',
            'design/people',
            'design/ai',
            'design/filesystem/client',
        ],
    ),
    page(
        D('places'),
        'library/lifecycle',
        ['Places', 'Map clustering', 'Place names'],
        ['design/metadata', 'design/licensing', 'design/ai'],
    ),
    page(
        D('people'),
        'library/lifecycle',
        ['Face clustering', 'People corrections'],
        ['design/metadata', 'design/ai', 'design/organization'],
    ),
    page(
        D('memories'),
        'library/lifecycle',
        ['Memory generators', 'Memory state'],
        [
            'design/metadata',
            'design/organization',
            'design/places',
            'design/people',
        ],
    ),

    page(D('server'), 'server/storage'),
    page(
        D('filesystem/server'),
        'server/storage',
        ['Server filesystem'],
        [
            'design/cryptography/encryption',
            'design/cryptography/provenance',
            'design/transfer',
            'design/transfer/upload',
            'design/transfer/durability',
            'design/versioning',
        ],
    ),
    page(
        D('filesystem/ledger'),
        'server/storage',
        ['Owner ledger', 'Index rebuild'],
        ['design/filesystem/server'],
    ),
    page(
        D('filesystem/operations'),
        'server/storage',
        ['Required services', 'Server clock', 'Migrations'],
        ['design/filesystem/server'],
    ),
    page(
        D('quota'),
        'server/storage',
        ['Quota accounting and enforcement'],
        [
            'design/filesystem/server',
            'design/transfer/upload',
            'design/federation',
            'design/web-upload',
        ],
    ),
    page(D('server/storage/failure-matrix'), 'server/storage', [
        'Failure classes',
    ]),
    page(
        D('authorization'),
        'server/access',
        ['Lifecycle action set', 'Freshness gates', 'Server-side membership'],
        [
            'design/cryptography/keys',
            'design/cryptography/provenance',
            'design/cryptography/mls',
            'design/authentication',
            'design/metadata',
        ],
    ),
    page(
        D('rate-limits'),
        'server/access',
        ['Rate limits'],
        ['design/filesystem/server'],
    ),
    page(
        D('activity-log'),
        'server/access',
        ['Account activity log'],
        ['design/authentication', 'design/authorization'],
    ),
    page(
        D('moderation'),
        'server/governance',
        ['Moderation', 'Reporting', 'Blocklists'],
        [
            'design/federation',
            'design/authentication',
            'design/transfer/durability',
            'design/authorization',
        ],
    ),
    page(D('server/runtime/metrics'), 'server/runtime', ['Metric catalogue']),

    page(D('sdk'), 'sdk/network'),
    page(
        D('sdk/network-path'),
        'sdk/network',
        ['SDK guarantees'],
        ['design/networking', 'design/versioning'],
    ),
    page(
        D('peering'),
        'sdk/peering',
        ['LAN discovery', 'Peer channel'],
        [
            'design/versioning',
            'design/cryptography/primitives',
            'design/cryptography/keys',
            'design/cryptography/encryption',
            'design/networking',
            'design/device-enrollment',
            'design/transfer/upload',
            'design/transfer/durability',
            'design/sync',
            'design/backup-recovery',
            'design/organization',
            'design/authorization',
            'design/filesystem/server',
        ],
    ),
    page(
        D('peering-delegation'),
        'sdk/peering',
        ['Upload delegation'],
        [
            'design/peering',
            'design/transfer/upload',
            'design/transfer/durability',
        ],
    ),

    page(D('apps'), 'apps/shared'),
    page(
        D('clients'),
        'apps/shared',
        ['Client validation duties', 'Sandboxed decoder'],
        [
            'design/principles',
            'design/versioning',
            'design/cryptography/keys',
            'design/metadata',
            'design/i18n',
            'design/networking',
            'design/sync',
            'design/notifications',
            'design/web-upload',
            'design/local-gallery',
            'design/places',
            'design/backup-recovery',
        ],
    ),
    page(D('apps/shared/ui-inventory'), 'apps/shared', ['UI elements']),
    page(D('apps/shared/inspection-tools'), 'apps/shared', [
        'Image inspection tools',
    ]),
    page(D('apps/shared/client-floor'), 'apps/shared', ['Client OS floors']),
    page(D('apps/shared/client-logs'), 'apps/shared', ['Client logs']),
    page('development/visual-language', 'apps/shared', [
        'Brand and docs-site presentation',
    ]),
    page(
        D('platform-integrations'),
        'apps/platform',
        ['OS integrations'],
        [
            'design/clients',
            'design/metadata',
            'design/sync',
            'design/transfer/download',
            'design/import/pipeline',
            'design/organization',
            'design/search',
            'design/local-gallery',
            'design/backup-recovery',
        ],
    ),
    page(D('apps/platform/background-transfer'), 'apps/platform', [
        'Background transfer',
    ]),
    page(D('apps/platform/push-relay'), 'apps/platform', ['Push relay']),

    page(
        D('threat-model'),
        'assurance/threat-model',
        ['Client classes'],
        [
            'design/cryptography/keys',
            'design/transfer/durability',
            'design/authorization',
            'design/filesystem/server',
            'design/networking',
            'design/federation',
            'design/web-upload',
            'design/peering',
            'design/clients',
            'design/platform-integrations',
        ],
    ),
    page(
        D('threat-model/risks'),
        'assurance/threat-model',
        ['Risk register'],
        [
            'design/threat-model',
            'design/cryptography/encryption',
            'design/metadata',
            'design/filesystem/server',
            'design/peering',
        ],
    ),
    page(
        D('threat-model/scenarios'),
        'assurance/threat-model',
        ['Damage scenarios'],
        ['design/threat-model', 'design/threat-model/validation'],
    ),
    page(
        D('threat-model/schema-rules'),
        'assurance/threat-model',
        ['Schema evolution', 'Deprecation'],
        [
            'design/principles',
            'design/versioning',
            'design/metadata',
            'design/authorization',
            'design/cryptography/keys',
        ],
    ),
    page(
        D('threat-model/validation'),
        'assurance/threat-model',
        ['Refuse-by-default validation invariants'],
        [
            'design/threat-model',
            'design/threat-model/schema-rules',
            'design/cryptography/keys',
            'design/cryptography/encryption',
            'design/transfer/upload',
            'design/transfer/durability',
            'design/federation',
            'design/web-upload',
        ],
    ),

    page('development/testing', 'process/quality', [
        'Test layers',
        'Test tiers',
    ]),
    page('development/performance', 'process/quality', [
        'Performance metrics',
        'Benchmarks',
    ]),
    page('development/supply-chain', 'process/quality', [
        'Supply-chain policy',
    ]),
    page('development/cycle', 'process/workflow', ['The cycle'], []),
    page(
        'development/sandbox',
        'process/workflow',
        ['Sandbox requirements'],
        ['design/versioning'],
    ),
    page('development/local-development', 'process/workflow'),
    page(D('developer-docs'), 'process/workflow', [
        'Developer-reference generation',
        'Audit status',
    ]),
];

/**
 * Retired routes and where their content went. Kept for good: a link to a
 * retired page outlives it.
 */
export const REDIRECTS = {
    '/design/core/crypto/streaming-encryption/':
        '/design/core/crypto/payloads/',
    '/design/core/crypto/single-shot-encryption/':
        '/design/core/crypto/payloads/',
    '/design/core/crypto/owner-group-key/':
        '/design/cryptography/keys/#owner-group-keys-ogks',
    '/features/smart-albums/': '/design/organization/',
    '/features/offline-library/': '/design/local-gallery/',
    '/design/module-map/': '/design/principles/',
    '/design/dependencies/': '/design/licensing/',
    '/design/cryptography/failure-modes/':
        '/design/backup-recovery/#recovery-paths',
    '/development/architecture/': '/development/components/',
    '/reference/crates/': '/reference/sdk/rust/',
    '/design/ai-weight-registry/': '/design/ai/#pinned-releases',
    '/design/library/lifecycle/search-quality/': '/design/ai/#the-engine',
    '/design/federation-pull/': '/design/federation/pull/',
    '/design/federation-albums/': '/design/federation/albums/',
};

/**
 * The post that tells the story of a page's contract, by blog entry id. Shown
 * on the page once the post is published; a draft shows nothing.
 *
 * @type {Record<string, string>}
 */
export const WHY = {
    'design/cryptography/encryption': 'blog/the-blob-format-part-by-part',
    'design/transfer': 'blog/transfers-on-bad-networks',
    'design/transfer/upload': 'blog/transfers-on-bad-networks',
    'design/thumbnails': 'blog/thumbnails-previews-and-jxl',
    'design/apps/platform/push-relay': 'blog/why-no-relay-became-a-relay',
    'design/principles': 'blog/docs-you-can-audit',
};
