import {
    copyFileSync,
    existsSync,
    mkdirSync,
    mkdtempSync,
    readFileSync,
    rmSync,
    writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import {
    abstractOf,
    BINDINGS_SURFACE,
    bucketOperations,
    CLI_SURFACE,
    curlExample,
    demoteHeadings,
    docProse,
    exampleFor,
    generate,
    nativeDocLinks,
    OPENAPI_DOCUMENT,
    OPENAPI_DOWNLOAD,
    operationAnchor,
    parseWasmSurface,
    readBindingsSurface,
    readCliSurface,
    readOpenApiDocument,
    readWasmSurface,
    renderApiPage,
    renderBindingsPage,
    renderCliPage,
    renderConventionsPage,
    renderWasmPage,
    resolveRustPath,
    sdkLinkTargets,
    supertypesOf,
    tsSignature,
    WASM_SURFACE,
} from './gen-reference.mjs';
import { headingAnchors } from './lib/markdown.mjs';
import { ARTIFACT as METADATA_SCHEMA } from './lib/metadata-schema.mjs';
import {
    API_GROUPS,
    groupForPath,
    referenceSidebar,
    SDK_PAGES,
} from './reference-groups.mjs';

/**
 * A repo-shaped temporary root: the two description artifacts at the paths the generator
 * reads, and the content directory it writes into.
 *
 * Fixtures rather than the committed artifacts wherever the assertion is about the
 * *generator*. The committed ones are used only where the assertion is about this
 * repository — that every operation it declares reaches a page.
 */
function fixtureRoot() {
    const root = mkdtempSync(join(tmpdir(), 'gen-reference-'));
    mkdirSync(join(root, 'capsule-cli'), { recursive: true });
    mkdirSync(join(root, 'capsule-server'), { recursive: true });
    mkdirSync(join(root, 'capsule-sdk'), { recursive: true });
    mkdirSync(join(root, 'capsule-wasm'), { recursive: true });
    mkdirSync(join(root, 'capsule-docs/src/content/docs/reference'), {
        recursive: true,
    });
    return root;
}

const MINIMAL_CLI = {
    schema: 1,
    name: 'capsule',
    about: 'A command line interface for Capsule',
    subcommands: [
        {
            name: 'import',
            about: 'Import files into a local Capsule library',
            args: [
                {
                    id: 'paths',
                    positional: true,
                    required: true,
                    repeatable: true,
                    takes_value: true,
                    value_names: ['PATH'],
                    help: 'Source file or directory to import',
                },
                {
                    id: 'provider',
                    long: 'provider',
                    positional: false,
                    required: false,
                    repeatable: false,
                    takes_value: true,
                    value_names: ['PROVIDER'],
                    possible_values: [
                        { name: 'takeout', help: 'A Takeout export' },
                    ],
                    help: 'Read the source as an export from this service',
                },
                {
                    id: 'force',
                    long: 'force',
                    short: 'f',
                    positional: false,
                    required: false,
                    repeatable: false,
                    takes_value: false,
                    help: 'Re-import files even if they already exist',
                },
            ],
        },
    ],
};

/** HTTP methods a path item may carry, per OpenAPI. */
const METHODS = new Set([
    'get',
    'put',
    'post',
    'delete',
    'options',
    'head',
    'patch',
    'trace',
]);

let root;

beforeEach(() => {
    root = fixtureRoot();
});

afterEach(() => {
    rmSync(root, { recursive: true, force: true });
});

function writeCli(surface) {
    writeFileSync(
        join(root, CLI_SURFACE),
        `${JSON.stringify(surface, null, 2)}\n`,
    );
}

const MINIMAL_BINDINGS = {
    schema: 1,
    namespace: 'capsule_sdk',
    uniffi: '0.31.1',
    languages: {
        swift: {
            source: 'capsule_sdk.swift',
            declarations: [
                {
                    kind: 'class',
                    name: 'FfiWorkspace',
                    signature: 'open class FfiWorkspace: FfiWorkspaceProtocol',
                    doc: 'A local workspace. See [`FfiSession`].',
                    members: [
                        {
                            kind: 'func',
                            name: 'sealAsset',
                            signature:
                                'open func sealAsset(bytes: Data) throws -> FfiAssetFacts',
                            doc: 'Seal one asset.\n\n# Errors\n\nFails on a locked workspace.',
                            members: [],
                        },
                    ],
                },
                {
                    kind: 'func',
                    name: 'evaluateAlerts',
                    signature:
                        'public func evaluateAlerts(input: FfiNotifyInput, now: String) throws -> [FfiAlert]',
                    doc: '',
                    members: [],
                },
            ],
        },
        kotlin: {
            source: 'uniffi/capsule_sdk/capsule_sdk.kt',
            declarations: [
                {
                    kind: 'fun',
                    name: 'evaluateAlerts',
                    signature:
                        'fun `evaluateAlerts`(`input`: FfiNotifyInput, `now`: kotlin.String): List<FfiAlert>',
                    doc: 'Evaluate alerts.',
                    members: [],
                },
            ],
        },
    },
};

const MINIMAL_WASM = `// The public surface of the capsule-wasm browser module.

/**
 * Whether the link is passphrase-protected. Calls [\`open_share\`] next.
 */
export function shareIsPassphraseProtected(wrapped_scope_b64: string): boolean;
/**
 * The opened scope of a share link.
 */
export class ShareScope {
  private constructor();
  free(): void;
  /**
   * \`"asset"\` or \`"album"\`.
   */
  scopeKind(): string;
  /**
   * The plaintext size.
   */
  readonly size: number;
}
`;

function writeSdk(bindings = MINIMAL_BINDINGS, wasm = MINIMAL_WASM) {
    writeFileSync(
        join(root, BINDINGS_SURFACE),
        `${JSON.stringify(bindings, null, 2)}\n`,
    );
    writeFileSync(join(root, WASM_SURFACE), wasm);
    mkdirSync(join(root, 'capsule-core'), { recursive: true });
    writeFileSync(
        join(root, METADATA_SCHEMA),
        readFileSync(resolve(import.meta.dirname, '../..', METADATA_SCHEMA)),
    );
}

function writeOpenApi(document) {
    mkdirSync(join(root, 'capsule-server'), { recursive: true });
    writeFileSync(
        join(root, OPENAPI_DOCUMENT),
        `${JSON.stringify(document, null, 2)}\n`,
    );
}

const MINIMAL_OPENAPI = {
    openapi: '3.2.0',
    info: {
        title: 'API',
        version: '0.0.0',
        description:
            'The shared contract.\n\n## Errors\n\nSwitch on `code`; see [i18n](../../capsule-docs/src/content/docs/design/i18n.md).',
    },
    paths: {
        '/v1/version': {
            get: {
                summary: 'The protocol range this server speaks.',
                operationId: 'version',
                responses: {
                    200: {
                        description: 'The range.',
                        content: {
                            'application/json': {
                                schema: {
                                    $ref: '#/components/schemas/VersionResponse',
                                },
                            },
                        },
                    },
                },
            },
        },
        '/v1/auth/login': {
            post: {
                summary: 'Exchange an email and password for a session.',
                description:
                    'Leading prose.\n\n# Two statuses, because there are two outcomes\n\nMore prose.',
                operationId: 'login_user',
                security: [{ bearer: [] }],
                requestBody: {
                    required: true,
                    content: {
                        'application/json': {
                            schema: {
                                $ref: '#/components/schemas/LoginRequest',
                            },
                        },
                    },
                },
                responses: {
                    401: { description: 'Invalid credentials' },
                    200: {
                        description: 'A session was opened.',
                        headers: {
                            'WWW-Authenticate': { schema: { type: 'string' } },
                        },
                        content: {
                            'application/json': {
                                schema: {
                                    $ref: '#/components/schemas/TokenResponse',
                                },
                            },
                        },
                    },
                },
            },
        },
        '/v1/albums/{album_id}/ops': {
            post: {
                summary: 'Apply a lifecycle write.',
                operationId: 'album_ops',
                parameters: [
                    {
                        name: 'album_id',
                        in: 'path',
                        description: "The album's identifier.",
                        required: true,
                        schema: { type: 'string' },
                    },
                ],
                responses: { 204: { description: 'Applied.' } },
            },
        },
    },
    components: {
        securitySchemes: {
            bearer: { type: 'http', scheme: 'bearer', bearerFormat: 'JWT' },
        },
        schemas: {
            VersionResponse: {
                type: 'object',
                title: 'VersionResponse',
                required: ['min'],
                properties: {
                    min: { type: 'integer', description: 'Lowest supported.' },
                },
            },
            LoginRequest: {
                type: 'object',
                title: 'LoginRequest',
                required: ['email'],
                properties: {
                    email: {
                        type: 'string',
                        description: 'The account email.',
                    },
                    device_id: {
                        type: ['string', 'null'],
                        description: 'Advisory. Gates nothing | really.',
                    },
                },
            },
            TokenResponse: {
                type: 'object',
                title: 'TokenResponse',
                properties: {
                    access: { type: 'string' },
                    kind: { $ref: '#/components/schemas/TokenKind' },
                },
            },
            TokenKind: {
                type: 'string',
                enum: ['bearer'],
                description: 'What the token is.',
            },
        },
    },
};

/**
 * The number of `|`-separated segments in a table row, read the way the GFM table tokenizer
 * reads it: a backslash escape is a pair, so `\|` is an escaped pipe but `\\|` is an escaped
 * backslash followed by a column separator.
 *
 * @param {string} line
 * @returns {number}
 */
function columnsOf(line) {
    return (
        [...line.matchAll(/\\[\s\S]|\|/g)].filter(([token]) => token === '|')
            .length + 1
    );
}

describe('demoteHeadings', () => {
    // `openapi.json` really does carry `# Two statuses, because there are two outcomes`
    // inside an operation description. Rendered as-is it injects a second H1 into a page
    // whose H1 is the Starlight title, and breaks the document outline for a screen reader.
    it('demotes an ATX heading by the offset', () => {
        expect(demoteHeadings('# Why it signs you in\n', 3)).toBe(
            '#### Why it signs you in\n',
        );
        expect(demoteHeadings('## Second\n', 3)).toBe('##### Second\n');
    });

    it('clamps at h6 rather than emitting a run of seven hashes', () => {
        expect(demoteHeadings('##### Deep\n', 3)).toBe('###### Deep\n');
    });

    it('leaves prose and a hash that is not a heading alone', () => {
        expect(demoteHeadings('a #tag and #hash\n', 2)).toBe(
            'a #tag and #hash\n',
        );
        expect(demoteHeadings('body text\n', 2)).toBe('body text\n');
    });

    // A closing fence carries no info string. Treating any ``` run as a closer ends the
    // block at the nested opener, which both demotes the example's comments and leaves
    // every real heading after it untouched — two failures from one input.
    it('does not let a nested fence with an info string close the block', () => {
        const source = ['```sh', '# a', '```js', '# b', '```', '# c'].join(
            '\n',
        );
        expect(demoteHeadings(source, 2)).toBe(
            ['```sh', '# a', '```js', '# b', '```', '### c'].join('\n'),
        );
    });

    // Leaving one alone silently is worse than not supporting it: an undemoted h1 in the
    // page body is the exact defect demotion exists to prevent, and it would publish
    // looking fine.
    it('refuses a setext heading rather than silently leaving it undemoted', () => {
        expect(() => demoteHeadings('Title\n=====\n', 2)).toThrow(/setext/i);
        expect(() => demoteHeadings('Title\n-----\n', 2)).toThrow(/Title/);
    });

    // CommonMark's underline is `= +` / `- +`, not two or more. Requiring two let the
    // single-character form through the check that exists to catch it — the defect arriving
    // through the guard against the defect.
    it('refuses a single-character setext underline', () => {
        expect(() => demoteHeadings('Title\n-\n', 2)).toThrow(/setext/i);
        expect(() => demoteHeadings('Title\n=\n', 2)).toThrow(/setext/i);
    });

    it('refuses an indented or trailing-spaced single-character underline', () => {
        expect(() => demoteHeadings('Title\n   -\n', 2)).toThrow(/setext/i);
        expect(() => demoteHeadings('Title\n= \n', 2)).toThrow(/setext/i);
    });

    it('does not mistake a thematic break or a table for a setext underline', () => {
        expect(() => demoteHeadings('para\n\n---\n', 2)).not.toThrow();
        expect(() => demoteHeadings('| a |\n| --- |\n', 2)).not.toThrow();
        expect(() => demoteHeadings('- item\n---\n', 2)).not.toThrow();
    });

    it('does not mistake an underline inside a fenced example for one', () => {
        expect(() =>
            demoteHeadings('```text\nTitle\n=====\n```\n', 2),
        ).not.toThrow();
    });

    it('does not demote a hash inside a fenced block', () => {
        const source = ['```sh', '# not a heading', '```', '# heading'].join(
            '\n',
        );
        expect(demoteHeadings(source, 2)).toBe(
            ['```sh', '# not a heading', '```', '### heading'].join('\n'),
        );
    });
});

describe('readCliSurface', () => {
    it('names the missing artifact rather than emitting a stub page', () => {
        expect(() => readCliSurface(root)).toThrow(
            /capsule-cli\/cli-surface\.json/,
        );
    });

    // A stub would be the "confidently wrong" page `developer-docs.md` exists to prevent:
    // it publishes, it looks like reference, and it documents nothing.
    it('refuses a schema version it was not written against', () => {
        writeCli({ ...MINIMAL_CLI, schema: 2 });
        expect(() => readCliSurface(root)).toThrow(/schema/i);
    });

    // A well-formed but empty document used to render an empty h2, an empty usage fence, and
    // a generated banner — a page that builds green and documents nothing.
    it('refuses a document that parses but describes nothing', () => {
        writeCli({ schema: 1 });
        expect(() => readCliSurface(root)).toThrow(/no command name/);
        writeCli({ schema: 1, name: 'capsule', subcommands: [] });
        expect(() => readCliSurface(root)).toThrow(/no subcommands/);
    });

    it('refuses an unparseable artifact', () => {
        writeFileSync(join(root, CLI_SURFACE), '{ not json');
        expect(() => readCliSurface(root)).toThrow(/cli-surface\.json/);
    });
});

describe('renderCliPage', () => {
    it('renders every command in the tree', () => {
        const page = renderCliPage(MINIMAL_CLI);
        expect(page).toContain('## capsule');
        expect(page).toContain('### capsule import');
        expect(page).toContain('Import files into a local Capsule library');
    });

    it('opens with generated frontmatter and no audit', () => {
        const page = renderCliPage(MINIMAL_CLI);
        expect(page.startsWith('---\n')).toBe(true);
        expect(page).toMatch(/^generated:$/m);
        expect(page).not.toMatch(/^audit:/m);
        expect(page).toMatch(/^title: "Commands"$/m);
    });

    // A generated page is linted like any other on a machine that has built the site, and
    // a run of blank lines is the shape section assembly leaves behind.
    it('ends with exactly one newline and no run of blank lines', () => {
        const page = renderCliPage(MINIMAL_CLI);
        expect(page.endsWith('\n')).toBe(true);
        expect(page.endsWith('\n\n')).toBe(false);
        expect(page).not.toMatch(/\n{3,}/);
    });

    it('says it is generated, and by what', () => {
        expect(renderCliPage(MINIMAL_CLI)).toContain('gen-reference.mjs');
    });

    // The page body must not contain an h1: Starlight renders the frontmatter title as the
    // page's only h1, and a second one breaks the outline.
    it('emits no h1 in the body', () => {
        const body = renderCliPage(MINIMAL_CLI)
            .split('\n---\n')
            .slice(1)
            .join('\n---\n');
        expect(body.split('\n').filter((l) => /^# /.test(l))).toEqual([]);
    });

    it('spells a positional, a value-taking option, and a flag differently', () => {
        const page = renderCliPage(MINIMAL_CLI);
        expect(page).toContain('`<PATH>...`');
        expect(page).toContain('`--provider <PROVIDER>`');
        expect(page).toContain('`-f, --force`');
    });

    // A usage line that folds a required option into `[OPTIONS]` hands the reader a command
    // that fails to parse. `capsule import` really does require `--library <PATH>`.
    it('spells required options in the usage line rather than hiding them', () => {
        const surface = structuredClone(MINIMAL_CLI);
        surface.subcommands[0].args.push({
            id: 'library',
            long: 'library',
            positional: false,
            required: true,
            repeatable: false,
            takes_value: true,
            value_names: ['PATH'],
            help: 'Path to the library',
        });
        expect(renderCliPage(surface)).toContain(
            'capsule import <PATH>... --library <PATH> [OPTIONS]',
        );
    });

    it('renders the usage line from the argument surface', () => {
        expect(renderCliPage(MINIMAL_CLI)).toContain(
            'capsule import <PATH>... [OPTIONS]',
        );
    });

    // Markdown passes raw HTML through, so an unescaped placeholder disappears from the
    // rendered page — and an unclosed one takes the rest of the cell with it.
    it('escapes an angle bracket in help text', () => {
        const surface = structuredClone(MINIMAL_CLI);
        surface.subcommands[0].args[2].help = 'pass a <token> here';
        const page = renderCliPage(surface);
        expect(page).toContain('pass a &lt;token> here');
        expect(page).not.toContain('pass a <token> here');
    });

    // Options are a man-page list, not a table, so a `|` in a default or an enumerated value
    // is shown as written rather than escaped for a column it is not in.
    it('shows a pipe in a default value and in an enumerated value as written', () => {
        const surface = structuredClone(MINIMAL_CLI);
        surface.subcommands[0].args[1].possible_values = [{ name: 'x|y' }];
        surface.subcommands[0].args[1].default_values = ['a|b'];
        const page = renderCliPage(surface);
        expect(page).toContain('Values: `x|y`.');
        expect(page).toContain('Default: `a|b`.');
    });

    it('lays each command out as a man page', () => {
        const page = renderCliPage(MINIMAL_CLI);
        expect(page).toContain('<section class="man-cmd">');
        for (const label of ['Synopsis', 'Options', 'Commands']) {
            expect(page).toContain(`<p class="man-label">${label}</p>`);
        }
        expect(page).toContain('<div class="man-options">');
        expect(page).toMatch(/^- \[`capsule import`\]\(#capsule-import\)$/m);
    });

    // A pipe the help text already escapes must not gain a second backslash: `a\\|b` is an
    // escaped backslash and a column separator, which shifts every cell to its right.
    it('keeps an already-escaped pipe and a lone backslash intact', () => {
        const surface = structuredClone(MINIMAL_CLI);
        surface.subcommands[0].args[2].help = 'matches a\\|b, or c \\ d';
        const page = renderCliPage(surface);
        expect(page).toContain('matches a\\|b, or c \\ d');
        expect(page).not.toContain('a\\\\|b');
    });

    it('does not append "Repeatable." when the help already says it', () => {
        const surface = structuredClone(MINIMAL_CLI);
        surface.subcommands[0].args[0].help =
            'Flag an asset as a keeper (repeatable)';
        const page = renderCliPage(surface);
        expect(page).toContain('(repeatable).');
        expect(page).not.toContain('(repeatable). Repeatable.');
    });

    // The anchors are hand-built by joining command words, and the headings are slugged by
    // Starlight. Pinning them to one slugger here catches a divergence in a unit test rather
    // than in a link-validator failure at build time.
    it('emits only anchors its own headings answer', () => {
        const page = renderCliPage(MINIMAL_CLI);
        const anchors = headingAnchors(page);
        const linked = [...page.matchAll(/\]\(#([^)]+)\)/g)].map(
            (match) => match[1],
        );
        expect(linked.length).toBeGreaterThan(0);
        for (const anchor of linked) {
            expect(anchors.has(anchor)).toBe(true);
        }
    });

    it('lists an enumerated option value', () => {
        expect(renderCliPage(MINIMAL_CLI)).toContain('`takeout`');
    });

    // `clap` strips the full stop off a doc comment, so without this the appended facts run
    // straight on: "…folded into the imported assets Values: `takeout`."
    it('terminates help text before appending the facts after it', () => {
        const page = renderCliPage(MINIMAL_CLI);
        expect(page).toContain(
            'Read the source as an export from this service. Values: `takeout`.',
        );
        expect(page).toContain(
            '**Required.** Source file or directory to import. Repeatable.',
        );
    });
});

describe('generate', () => {
    it('is deterministic: two runs produce byte-identical pages', () => {
        writeCli(MINIMAL_CLI);
        writeOpenApi(MINIMAL_OPENAPI);
        writeSdk();
        const first = generate(root).map((path) =>
            readFileSync(join(root, path), 'utf8'),
        );
        const second = generate(root).map((path) =>
            readFileSync(join(root, path), 'utf8'),
        );
        expect(second).toEqual(first);
        expect(first.length).toBeGreaterThan(0);
    });

    it('marks only the pages of a stale artifact', () => {
        writeCli(MINIMAL_CLI);
        writeOpenApi(MINIMAL_OPENAPI);
        writeSdk();
        const written = generate(root, { stale: [CLI_SURFACE] });
        for (const path of written) {
            const body = readFileSync(join(root, path), 'utf8');
            expect(/^ {2}stale: true$/m.test(body)).toBe(
                path.includes('/cli/'),
            );
        }
    });

    it('fails, writing nothing, when an artifact is missing', () => {
        expect(() => generate(root)).toThrow(/cli-surface\.json/);
        expect(
            existsSync(
                join(
                    root,
                    'capsule-docs/src/content/docs/reference/cli/commands.md',
                ),
            ),
        ).toBe(false);
    });

    // A page a later run no longer emits stays on disk otherwise, and the directory is
    // gitignored, so nothing ever shows it: Astro keeps routing and indexing a page no
    // artifact describes, on this machine and on no CI runner.
    it('clears output it no longer emits', () => {
        writeCli(MINIMAL_CLI);
        writeOpenApi(MINIMAL_OPENAPI);
        writeSdk();
        generate(root);
        const orphan = join(
            root,
            'capsule-docs/src/content/docs/reference/api/retired-group.md',
        );
        writeFileSync(orphan, '---\ntitle: Gone\naudit: none\n---\n');
        generate(root);
        expect(existsSync(orphan)).toBe(false);
    });

    // The overviews are siblings of the generated directories precisely so that clearing
    // one cannot take a hand-written page with it.
    it('does not clear the hand-written overview beside the generated directory', () => {
        writeCli(MINIMAL_CLI);
        writeOpenApi(MINIMAL_OPENAPI);
        writeSdk();
        const overview = join(
            root,
            'capsule-docs/src/content/docs/reference/cli.md',
        );
        writeFileSync(overview, '---\ntitle: CLI\naudit: none\n---\n');
        generate(root);
        expect(existsSync(overview)).toBe(true);
    });

    // The SDK directory holds a hand-written page beside the generated ones, so it is
    // cleared file by file: an orphan goes, the Rust page stays.
    it('clears an orphan in the SDK directory but keeps the hand-written Rust page', () => {
        writeCli(MINIMAL_CLI);
        writeOpenApi(MINIMAL_OPENAPI);
        writeSdk();
        const sdk = join(root, 'capsule-docs/src/content/docs/reference/sdk');
        mkdirSync(sdk, { recursive: true });
        const rust = join(sdk, 'rust.md');
        const orphan = join(sdk, 'retired-language.md');
        writeFileSync(rust, '---\ntitle: Rust\naudit: none\n---\n');
        writeFileSync(orphan, '---\ntitle: Gone\naudit: none\n---\n');
        const written = generate(root);
        expect(existsSync(rust)).toBe(true);
        expect(existsSync(orphan)).toBe(false);
        for (const page of SDK_PAGES.filter((p) => p.artifact !== null)) {
            expect(written).toContain(
                `capsule-docs/src/content/docs/reference/sdk/${page.slug}.md`,
            );
        }
        expect(written).not.toContain(
            'capsule-docs/src/content/docs/reference/sdk/rust.md',
        );
    });

    it('publishes the exact OpenAPI document beside the pages', () => {
        writeCli(MINIMAL_CLI);
        writeOpenApi(MINIMAL_OPENAPI);
        writeSdk();
        generate(root);
        expect(
            readFileSync(
                join(root, 'capsule-docs/public', OPENAPI_DOWNLOAD.slice(1)),
                'utf8',
            ),
        ).toBe(readFileSync(join(root, OPENAPI_DOCUMENT), 'utf8'));
    });

    it('fails, naming the artifact, when an SDK dump is missing', () => {
        writeCli(MINIMAL_CLI);
        writeOpenApi(MINIMAL_OPENAPI);
        expect(() => generate(root)).toThrow(/bindings-surface\.json/);
    });
});

describe('the SDK pages', () => {
    const swift = SDK_PAGES.find((page) => page.slug === 'swift');
    const kotlin = SDK_PAGES.find((page) => page.slug === 'kotlin');
    const wasm = SDK_PAGES.find((page) => page.slug === 'wasm');

    it('reads a wasm digest into functions and classes, members included', () => {
        const declarations = parseWasmSurface(MINIMAL_WASM);
        expect(declarations.map((d) => [d.kind, d.name])).toEqual([
            ['function', 'shareIsPassphraseProtected'],
            ['class', 'ShareScope'],
        ]);
        const scope = declarations[1];
        expect(scope.signature).toBe('export class ShareScope');
        expect(scope.doc).toBe('The opened scope of a share link.');
        expect(scope.members.map((m) => [m.kind, m.name])).toEqual([
            ['method', 'free'],
            ['method', 'scopeKind'],
            ['property', 'size'],
        ]);
        expect(scope.members[1].doc).toBe('`"asset"` or `"album"`.');
        expect(scope.members[0].doc).toBe('');
    });

    it('reads an interface and a public constructor of a wasm digest', () => {
        const page = renderWasmPage(
            wasm,
            parseWasmSurface(
                'export interface Tokens {\n    readonly device?: string | null;\n}\n' +
                    'export class Api {\n    constructor(base: string);\n}\n',
            ),
        );
        expect(page).toContain('## Interfaces');
        expect(page).toContain('readonly device?: string | null;');
        expect(page).toContain('constructor(base: string);');
    });

    it('refuses a wasm digest line it does not recognize', () => {
        expect(() =>
            parseWasmSurface('export const answer: number;\n'),
        ).toThrow(/unrecognized declaration/);
    });

    it('refuses a wasm digest that declares nothing', () => {
        expect(() => parseWasmSurface('// banner only\n')).toThrow(
            /declares nothing/,
        );
    });

    it('refuses a class block that never closes', () => {
        expect(() =>
            parseWasmSurface('export class A {\n  free(): void;\n'),
        ).toThrow(/never closes/);
    });

    it('renders the wasm page with signatures, prose and member headings', () => {
        const page = renderWasmPage(wasm, parseWasmSurface(MINIMAL_WASM));
        expect(page).toMatch(/^---\ntitle: "Browser \(WASM\)"\n/);
        expect(page).toContain('## Functions');
        expect(page).toContain('### `shareIsPassphraseProtected`');
        expect(page).toContain(
            '```ts wrap\nexport function shareIsPassphraseProtected(wrapped_scope_b64: string): boolean;\n```',
        );
        expect(page).toContain('## Classes');
        expect(page).toContain(
            '#### <a id="sharescope-scopekind" class="sdk-anchor"></a>`scopeKind`',
        );
        expect(page).not.toContain('private constructor');
        // rustdoc's shorthand link is unwrapped to its code span, not printed with brackets.
        expect(page).toContain('Calls `open_share` next.');
        expect(page.endsWith('\n')).toBe(true);
        expect(page.endsWith('\n\n')).toBe(false);
    });

    it('renders each binding language from its own half of the dump', () => {
        const swiftPage = renderBindingsPage(swift, MINIMAL_BINDINGS);
        const kotlinPage = renderBindingsPage(kotlin, MINIMAL_BINDINGS);
        expect(swiftPage).toContain('```swift wrap\nopen class FfiWorkspace');
        expect(swiftPage).toContain('class="sdk-anchor"></a>`sealAsset`');
        expect(swiftPage).not.toContain('```kotlin');
        expect(kotlinPage).toContain('```kotlin wrap\nfun `evaluateAlerts`');
        expect(kotlinPage).not.toContain('FfiWorkspace');
        // Functions are listed before classes, whatever order the dump holds them in.
        expect(swiftPage.indexOf('## Functions')).toBeLessThan(
            swiftPage.indexOf('## Classes'),
        );
    });

    it('opens every SDK page as generated, with no audit', () => {
        // A generated page tracks its artifact; it has no audit state, and
        // PageTitle.astro refuses a page that claims both.
        for (const page of [
            renderWasmPage(wasm, parseWasmSurface(MINIMAL_WASM)),
            renderBindingsPage(swift, MINIMAL_BINDINGS),
            renderBindingsPage(kotlin, MINIMAL_BINDINGS),
        ]) {
            const frontmatter = /^---\n([\s\S]*?)\n---\n/.exec(page);
            expect(frontmatter?.[1]).toMatch(/^generated:$/m);
            expect(frontmatter?.[1]).not.toMatch(/^audit:/m);
        }
    });

    it('demotes a heading inside a member doc comment below the member', () => {
        const page = renderBindingsPage(swift, MINIMAL_BINDINGS);
        expect(page).toContain('##### Errors');
        const body = page.split('\n---\n').slice(1).join('\n---\n');
        expect(body.split('\n').filter((l) => /^# /.test(l))).toEqual([]);
    });

    it('refuses a declaration kind no section lists', () => {
        const dump = structuredClone(MINIMAL_BINDINGS);
        dump.languages.swift.declarations[1].kind = 'typealias';
        expect(() => renderBindingsPage(swift, dump)).toThrow(
            /typealias, which no section/,
        );
    });

    it('refuses a binding dump with an unknown schema or an empty language', () => {
        writeSdk({ ...MINIMAL_BINDINGS, schema: 2 });
        expect(() => readBindingsSurface(root)).toThrow(/schema 2/);
        const empty = structuredClone(MINIMAL_BINDINGS);
        empty.languages.kotlin.declarations = [];
        writeSdk(empty);
        expect(() => readBindingsSurface(root)).toThrow(/no kotlin/);
        const platform = structuredClone(MINIMAL_BINDINGS);
        platform.languages.swift.platform = { source: 'x', declarations: {} };
        writeSdk(platform);
        expect(() => readBindingsSurface(root)).toThrow(/swift platform/);
    });

    it('puts the generated conventions page right after the REST overview', () => {
        const rest = referenceSidebar().find(
            (item) => item.label === 'REST API',
        );
        expect(rest.items.slice(0, 2)).toEqual([
            { slug: 'reference/api' },
            { slug: 'reference/api/conventions' },
        ]);
    });

    it('lists every SDK page in the sidebar, last', () => {
        const sidebar = referenceSidebar();
        const sdk = sidebar.find((item) => item.label === 'SDK');
        expect(sdk.items.map((item) => item.slug)).toEqual([
            'reference/sdk',
            ...SDK_PAGES.map((page) => `reference/sdk/${page.slug}`),
        ]);
        expect(sidebar.at(-1)).toBe(sdk);
    });
});

describe('the native SDK layouts', () => {
    const swift = SDK_PAGES.find((page) => page.slug === 'swift');
    const kotlin = SDK_PAGES.find((page) => page.slug === 'kotlin');
    const wasm = SDK_PAGES.find((page) => page.slug === 'wasm');

    it('lays Swift out as DocC: eyebrow, abstract, Declaration, Topics', () => {
        const page = renderBindingsPage(swift, MINIMAL_BINDINGS);
        expect(page).toContain('<nav class="sdk-index" data-tool="docc"');
        expect(page).toContain('<section class="sdk-symbol" data-tool="docc">');
        expect(page).toContain(
            '<p class="sdk-kind" data-kind="class">Class</p>',
        );
        expect(page).toContain('<p class="sdk-label">Declaration</p>');
        expect(page).toContain('<p class="sdk-label sdk-topics">Topics</p>');
        expect(page).toContain('<p class="sdk-label">Instance Methods</p>');
        expect(page).toContain(
            '#### <a id="ffiworkspace-sealasset" class="sdk-anchor"></a>`sealAsset`',
        );
        // The abstract is the first sentence; the rest is the Overview.
        expect(page).toMatch(
            /<div class="sdk-abstract">\n\nA local workspace\.\n\n<\/div>/,
        );
        expect(page).toContain('<p class="sdk-label">Overview</p>');
    });

    it('lays Kotlin out as Dokka: kind chip, summary table', () => {
        const page = renderBindingsPage(kotlin, MINIMAL_BINDINGS);
        expect(page).toContain('<nav class="sdk-index" data-tool="dokka"');
        expect(page).toContain('<p class="sdk-kind" data-kind="fun">fun</p>');
        expect(page).toContain('| Name | Summary |');
        expect(page).toContain(
            '| [`evaluateAlerts`](#evaluatealerts) | Evaluate alerts. |',
        );
    });

    it('lays the browser module out as TypeDoc: chips, Parameters, Returns, source', () => {
        const page = renderWasmPage(wasm, parseWasmSurface(MINIMAL_WASM));
        expect(page).toContain('<nav class="sdk-index" data-tool="typedoc"');
        expect(page).toContain(
            '<p class="sdk-kind" data-kind="function">Function</p>',
        );
        expect(page).toContain('<p class="sdk-label">Parameters</p>');
        expect(page).toContain('- `wrapped_scope_b64`: `string`');
        expect(page).toContain('<p class="sdk-label">Returns</p>');
        expect(page).toContain('<p class="sdk-label">Methods</p>');
        expect(page).toContain('<p class="sdk-label">Properties</p>');
        expect(page).toContain(
            '<p class="sdk-source">Defined in <code>wasm-surface.d.ts</code></p>',
        );
    });

    it('refuses a member kind no topic lists', () => {
        const bindings = structuredClone(MINIMAL_BINDINGS);
        bindings.languages.swift.declarations[0].members[0].kind = 'subscript';
        expect(() => renderBindingsPage(swift, bindings)).toThrow(
            /subscript, which no topic/,
        );
    });

    it('links a rustdoc shorthand to a symbol on the page, and unwraps one that is not', () => {
        const anchors = new Map([['ShareScope', 'sharescope']]);
        expect(docProse('See [`ShareScope`].', 0, anchors)).toBe(
            'See [`ShareScope`](#sharescope).',
        );
        expect(docProse('See [`FfiSession`].', 0, anchors)).toBe(
            'See `FfiSession`.',
        );
    });

    it('takes the first sentence as the abstract, ignoring a full stop inside code', () => {
        expect(abstractOf('Reads `a.b` first. Then more.')).toBe(
            'Reads `a.b` first.',
        );
        expect(abstractOf('No full stop')).toBe('No full stop');
        expect(abstractOf('One.\n\nTwo.')).toBe('One.');
    });

    it('splits a TypeScript signature into parameters and a return type', () => {
        expect(
            tsSignature(
                'export function f(a: string, b?: Map<string, number> | null): Out;',
            ),
        ).toEqual({
            parameters: [
                { name: 'a', optional: false, type: 'string' },
                {
                    name: 'b',
                    optional: true,
                    type: 'Map<string, number> | null',
                },
            ],
            returns: 'Out',
        });
        expect(tsSignature('free(): void;')).toEqual({
            parameters: [],
            returns: 'void',
        });
        expect(tsSignature('readonly size: number;')).toBeNull();
        expect(
            tsSignature(
                'export function on(cb: (x: T) => void, ...rest: U[]): R;',
            ),
        ).toEqual({
            parameters: [
                { name: 'cb', optional: false, type: '(x: T) => void' },
                { name: '...rest', optional: false, type: 'U[]' },
            ],
            returns: 'R',
        });
    });
});

/** A dump shaped like the real one where rustdoc paths cross languages. */
const LINKED_BINDINGS = {
    schema: 1,
    namespace: 'capsule_sdk',
    uniffi: '0.31.1',
    languages: {
        swift: {
            source: 'capsule_sdk.swift',
            declarations: [
                {
                    kind: 'class',
                    name: 'FfiWorkspace',
                    signature: 'open class FfiWorkspace: FfiWorkspaceProtocol',
                    doc: 'A workspace.',
                    members: [
                        {
                            kind: 'static func',
                            name: 'create',
                            signature:
                                'public static func create(tier: FfiDeviceTier) throws -> FfiWorkspace',
                            doc: 'Create one.',
                            members: [],
                        },
                        {
                            kind: 'func',
                            name: 'applySyncEntry',
                            signature:
                                'open func applySyncEntry(entry: FfiSyncEntry) throws',
                            doc: 'As [`create`](Self::create), then see [`fetch`](crate::ffi::FfiSession::fetch_blob_to_path) and [`HistorySources`](crate::sync::HistorySources).',
                            members: [],
                        },
                    ],
                },
                {
                    kind: 'class',
                    name: 'FfiSession',
                    signature: 'open class FfiSession: FfiSessionProtocol',
                    doc: '',
                    members: [
                        {
                            kind: 'func',
                            name: 'fetchBlobToPath',
                            signature:
                                'open func fetchBlobToPath(path: String) async throws',
                            doc: '',
                            members: [],
                        },
                    ],
                },
                {
                    kind: 'enum',
                    name: 'FfiDeviceTier',
                    signature: 'public enum FfiDeviceTier',
                    doc: '',
                    members: [
                        {
                            kind: 'case',
                            name: 'low',
                            signature: 'case low',
                            doc: 'See [`FfiError::Auth`].',
                            members: [],
                        },
                    ],
                },
            ],
        },
        kotlin: {
            source: 'uniffi/capsule_sdk/capsule_sdk.kt',
            declarations: [
                {
                    kind: 'fun',
                    name: 'syncedHistorySources',
                    signature:
                        'fun `syncedHistorySources`(`entry`: FfiSyncEntry): FfiSyncEntry',
                    doc: '',
                    members: [],
                },
                {
                    kind: 'class',
                    name: 'FfiWorkspace',
                    signature: 'open class FfiWorkspace: FfiWorkspaceInterface',
                    doc: 'Built by [`synced_history_sources`](crate::ffi::synced_history_sources).',
                    members: [
                        {
                            kind: 'fun',
                            name: 'create',
                            signature:
                                '@Throws(FfiException::class) fun create(tier: FfiDeviceTier): FfiWorkspace',
                            doc: 'Create one; [`Self::open`] reopens it.',
                            members: [],
                        },
                        {
                            kind: 'fun',
                            name: 'open',
                            signature: 'fun open(): FfiWorkspace',
                            doc: '',
                            members: [],
                        },
                    ],
                },
                {
                    kind: 'enum class',
                    name: 'FfiDeviceTier',
                    signature: 'enum class FfiDeviceTier',
                    doc: '',
                    members: [
                        {
                            kind: 'entry',
                            name: 'LOW',
                            signature: 'LOW',
                            doc: '',
                            members: [],
                        },
                    ],
                },
                {
                    kind: 'sealed class',
                    name: 'FfiException',
                    signature: 'sealed class FfiException: kotlin.Exception()',
                    doc: '',
                    members: [
                        {
                            kind: 'variant',
                            name: 'Auth',
                            signature: 'class Auth(): FfiException()',
                            doc: 'Rejected; compare [`FfiDeviceTier::Low`](Self::Auth).',
                            members: [],
                        },
                    ],
                },
            ],
        },
    },
};

describe('rustdoc paths in SDK prose', () => {
    const swift = SDK_PAGES.find((page) => page.slug === 'swift');
    const kotlin = SDK_PAGES.find((page) => page.slug === 'kotlin');
    const kotlinTargets = sdkLinkTargets(
        LINKED_BINDINGS.languages.kotlin.declarations,
    );

    it('resolves Self, a crate path, a type path and a free function to anchors', () => {
        expect(
            resolveRustPath('Self::open', kotlinTargets, 'FfiWorkspace'),
        ).toBe('ffiworkspace-open');
        expect(
            resolveRustPath('crate::ffi::FfiWorkspace::create', kotlinTargets),
        ).toBe('ffiworkspace-create');
        expect(resolveRustPath('FfiDeviceTier::Low', kotlinTargets)).toBe(
            'ffidevicetier-low',
        );
        expect(
            resolveRustPath(
                'crate::ffi::synced_history_sources',
                kotlinTargets,
            ),
        ).toBe('syncedhistorysources');
        expect(resolveRustPath('FfiWorkspace', kotlinTargets)).toBe(
            'ffiworkspace',
        );
    });

    it('never links a path through another module to the export that shares its name', () => {
        // `crate::fetch::render_step` is the internal function; the export of the same
        // name lives in `crate::ffi`.
        expect(
            resolveRustPath(
                'crate::fetch::synced_history_sources',
                kotlinTargets,
            ),
        ).toBeNull();
        expect(
            resolveRustPath(
                'crate::ffi::ladder::synced_history_sources',
                kotlinTargets,
            ),
        ).toBe('syncedhistorysources');
        expect(
            resolveRustPath('super::synced_history_sources', kotlinTargets),
        ).toBe('syncedhistorysources');
    });

    it('spells a Rust error type as the Kotlin exception uniffi renames it to', () => {
        expect(resolveRustPath('FfiError::Auth', kotlinTargets)).toBe(
            'ffiexception-auth',
        );
    });

    it('resolves nothing the page does not document', () => {
        expect(
            resolveRustPath('crate::sync::HistorySources', kotlinTargets),
        ).toBeNull();
        expect(resolveRustPath('Self::open', kotlinTargets)).toBeNull();
        expect(
            resolveRustPath(
                'crate::recovery::FfiWorkspace::open',
                kotlinTargets,
            ),
        ).toBeNull();
        expect(resolveRustPath('FfiMissing::open', kotlinTargets)).toBeNull();
        expect(
            resolveRustPath('FfiWorkspace::open::deeper', kotlinTargets),
        ).toBeNull();
        expect(
            resolveRustPath('Self::missing', kotlinTargets, 'FfiWorkspace'),
        ).toBeNull();
    });

    it('never publishes a rustdoc path as a link target', () => {
        for (const page of [
            renderBindingsPage(swift, LINKED_BINDINGS),
            renderBindingsPage(kotlin, LINKED_BINDINGS),
        ]) {
            expect(page).not.toMatch(/\]\((?:Self|crate|super)::/);
            expect(page).not.toMatch(/\]\(Ffi\w+::/);
        }
    });

    it('links a rustdoc path to the member it names, in the reader’s spelling', () => {
        const page = renderBindingsPage(swift, LINKED_BINDINGS);
        expect(page).toContain('As [`create`](#ffiworkspace-create)');
        expect(page).toContain('see [`fetch`](#ffisession-fetchblobtopath)');
        // Not on the page: the words stay, the link goes.
        expect(page).toContain('and `HistorySources`.');
    });

    it('resolves a rustdoc path written as shorthand', () => {
        const page = renderBindingsPage(kotlin, LINKED_BINDINGS);
        expect(page).toContain('[`Self::open`](#ffiworkspace-open) reopens it');
        expect(page).toContain(
            'Built by [`synced_history_sources`](#syncedhistorysources).',
        );
        // Swift documents no FfiError, so the shorthand unwraps.
        expect(renderBindingsPage(swift, LINKED_BINDINGS)).toContain(
            'See `FfiError::Auth`.',
        );
    });

    it('drops a rustdoc path link on a REST page, whatever its first segment', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        document.paths['/v1/auth/login'].post.description =
            'See [`a`](Self::a), [`b`](super::b), [`c`](crate::c) and [`d`](FfiWorkspace::d).';
        const rendered = renderApiPage(
            API_GROUPS.find((entry) => entry.slug === 'auth'),
            bucketOperations(document).get('auth'),
            document,
        );
        expect(rendered).toContain('See `a`, `b`, `c` and `d`.');
    });
});

describe('SDK member permalinks and signature types', () => {
    const swift = SDK_PAGES.find((page) => page.slug === 'swift');
    const kotlin = SDK_PAGES.find((page) => page.slug === 'kotlin');

    it('gives every member a stable anchor, linked from its name in a member list', () => {
        const page = renderBindingsPage(kotlin, LINKED_BINDINGS);
        expect(page).toContain(
            '- <a id="ffiworkspace-create" class="sdk-anchor" href="#ffiworkspace-create">`create`</a>',
        );
        expect(page).toContain('id="ffidevicetier-low"');
        expect(page).toContain('id="ffiexception-auth"');
    });

    it('anchors a member rendered as a heading inside a Markdown heading', () => {
        // A Markdown heading keeps Starlight's permalink button and the untranslated code
        // span; the anchor's `id` leads its tag, where headingAnchors reads it.
        const page = renderBindingsPage(swift, LINKED_BINDINGS);
        expect(page).toMatch(
            /^#### <a id="ffiworkspace-create" class="sdk-anchor"><\/a>`create`$/m,
        );
        expect(headingAnchors(page).has('ffiworkspace-create')).toBe(true);
        expect(headingAnchors(page).has('ffiworkspace-applysyncentry')).toBe(
            true,
        );
    });

    it('lists the documented types a signature names, linked, once each', () => {
        const page = renderBindingsPage(kotlin, LINKED_BINDINGS);
        // A member signature: every documented type it names, in order, its own type left
        // out, since the reader is already in that type's section.
        const create = page.slice(
            page.indexOf('id="ffiworkspace-create"'),
            page.indexOf('id="ffiworkspace-open"'),
        );
        expect(create).toContain(
            'Types: [`FfiException`](#ffiexception), [`FfiDeviceTier`](#ffidevicetier)\n',
        );
        expect(create).not.toContain('[`FfiWorkspace`](#ffiworkspace)');
        // A declaration does not list itself.
        const tier = page.slice(
            page.indexOf('### `FfiDeviceTier`'),
            page.indexOf('id="ffidevicetier-low"'),
        );
        expect(tier).not.toContain('Types:');
    });

    it('names each type once, and never a function', () => {
        const bindings = structuredClone(LINKED_BINDINGS);
        bindings.languages.kotlin.declarations[1].members[1].signature =
            'fun open(a: FfiDeviceTier, b: FfiDeviceTier, syncedHistorySources: FfiDeviceTier): FfiDeviceTier';
        const page = renderBindingsPage(kotlin, bindings);
        const open = page.slice(page.indexOf('id="ffiworkspace-open"'));
        expect(open).toContain('Types: [`FfiDeviceTier`](#ffidevicetier)\n');
        expect(open).not.toContain('(#syncedhistorysources)');
    });

    it('refuses two members that would share an anchor or a spelling', () => {
        const overload = structuredClone(LINKED_BINDINGS);
        const members = overload.languages.kotlin.declarations[1].members;
        members.push({ ...members[0] });
        expect(() => renderBindingsPage(kotlin, overload)).toThrow(
            /share the anchor #ffiworkspace-create/,
        );
        const alike = structuredClone(LINKED_BINDINGS);
        alike.languages.kotlin.declarations[1].members.push({
            ...members[0],
            name: 'o_pen',
        });
        expect(() => renderBindingsPage(kotlin, alike)).toThrow(
            /spelled alike/,
        );
    });

    it('says Java callers are untested, and why the page is not Dokka', () => {
        const page = renderBindingsPage(kotlin, MINIMAL_BINDINGS);
        expect(page).toContain('calling them from Java is untested');
        expect(page).toContain('[](/design/developer-docs/#why-not-dokka)');
        expect(renderBindingsPage(swift, MINIMAL_BINDINGS)).not.toContain(
            'Java',
        );
    });

    it('lists no types for a signature that names none on the page', () => {
        const page = renderBindingsPage(kotlin, MINIMAL_BINDINGS);
        expect(page).not.toContain('Types:');
    });
});

/** LINKED_BINDINGS with the callback interfaces and the adapters that implement them. */
const PLATFORM_BINDINGS = (() => {
    const dump = structuredClone(LINKED_BINDINGS);
    const signerDoc = {
        enroll: 'Create the key under `key_alias`, as [`Self::classical_public_key`] returns it.',
        assertNonExportable: '',
    };
    dump.languages.kotlin.declarations.push(
        {
            kind: 'interface',
            name: 'FfiHardwareSigner',
            signature: 'interface FfiHardwareSigner',
            doc: 'A platform key store.',
            members: [
                {
                    kind: 'fun',
                    name: 'enroll',
                    signature:
                        'fun enroll(keyAlias: kotlin.String): kotlin.ByteArray',
                    doc: signerDoc.enroll,
                    members: [],
                },
                {
                    kind: 'fun',
                    name: 'classicalPublicKey',
                    signature:
                        'fun classicalPublicKey(keyAlias: kotlin.String): kotlin.ByteArray',
                    doc: '',
                    members: [],
                },
            ],
        },
        {
            kind: 'sealed class',
            name: 'FfiHardwareSignerException',
            signature:
                'sealed class FfiHardwareSignerException: kotlin.Exception()',
            doc: '',
            members: [
                {
                    kind: 'variant',
                    name: 'Exportable',
                    signature:
                        'class Exportable(): FfiHardwareSignerException()',
                    doc: '',
                    members: [],
                },
            ],
        },
    );
    dump.languages.kotlin.platform = {
        source: 'capsule-core-kotlin/src/main/kotlin/com/justin13888/capsule/hardware',
        declarations: [
            {
                kind: 'class',
                name: 'SoftwareSigner',
                signature:
                    'class SoftwareSigner(seed: ByteArray) : FfiHardwareSigner',
                doc: 'Software [FfiHardwareSigner]: [assertNonExportable] throws [FfiHardwareSignerException.Exportable]; seeded from [seed].',
                members: [
                    {
                        kind: 'constructor',
                        name: 'SoftwareSigner',
                        signature: 'constructor(seed: ByteArray)',
                        doc: '',
                        members: [],
                    },
                    {
                        kind: 'fun',
                        name: 'enroll',
                        signature:
                            'override fun enroll(keyAlias: String): ByteArray',
                        doc: '',
                        members: [],
                    },
                    {
                        kind: 'fun',
                        name: 'assertNonExportable',
                        signature:
                            'override fun assertNonExportable(keyAlias: String)',
                        doc: 'Always throws.',
                        members: [],
                    },
                ],
            },
        ],
    };
    dump.languages.swift.declarations.push({
        kind: 'protocol',
        name: 'FfiHardwareSigner',
        signature: 'public protocol FfiHardwareSigner: AnyObject, Sendable',
        doc: '',
        members: [
            {
                kind: 'func',
                name: 'assertNonExportable',
                signature: 'func assertNonExportable(keyAlias: String) throws',
                doc: '',
                members: [],
            },
        ],
    });
    dump.languages.swift.platform = {
        source: 'capsule-core-swift/Sources/CapsuleHardware',
        declarations: [
            {
                kind: 'class',
                name: 'SoftwareSigner',
                signature:
                    'public final class SoftwareSigner: FfiHardwareSigner, @unchecked Sendable',
                doc: 'A software ``FfiHardwareSigner``; see ``assertNonExportable(keyAlias:)``.',
                members: [
                    {
                        kind: 'func',
                        name: 'assertNonExportable',
                        signature:
                            'public func assertNonExportable(keyAlias: String) throws',
                        doc: '',
                        members: [],
                    },
                ],
            },
        ],
    };
    return dump;
})();

describe('the platform adapters on the binding pages', () => {
    const swift = SDK_PAGES.find((page) => page.slug === 'swift');
    const kotlin = SDK_PAGES.find((page) => page.slug === 'kotlin');

    it('follows the generated declarations with the adapters, named as hand-written', () => {
        const page = renderBindingsPage(kotlin, PLATFORM_BINDINGS);
        const section = page.indexOf('## Platform adapters');
        expect(section).toBeGreaterThan(page.indexOf('## Classes'));
        expect(page.slice(section)).toContain(
            'Hand-written in `capsule-core-kotlin/src/main/kotlin/com/justin13888/capsule/hardware`',
        );
        expect(page.slice(section)).toContain('### `SoftwareSigner`');
        // The index lists them too, under their own label.
        const index = page.slice(0, page.indexOf('</nav>'));
        expect(index).toContain('<p class="sdk-label">Platform adapters</p>');
        expect(index).toContain('[`SoftwareSigner`](#softwaresigner)');
    });

    it('resolves KDoc links, the enclosing class’s members included', () => {
        const page = renderBindingsPage(kotlin, PLATFORM_BINDINGS);
        expect(page).toContain(
            'Software [`FfiHardwareSigner`](#ffihardwaresigner): [`assertNonExportable`](#softwaresigner-assertnonexportable) throws [`FfiHardwareSignerException.Exportable`](#ffihardwaresignerexception-exportable); seeded from `seed`.',
        );
    });

    it('leaves Markdown links and reference definitions alone', () => {
        expect(
            nativeDocLinks(
                '[a](https://x.invalid) [b][c]\n[c]: https://y.invalid',
            ),
        ).toBe('[a](https://x.invalid) [b][c]\n[c]: https://y.invalid');
        expect(nativeDocLinks('See [Type.member]: it.')).toBe(
            'See [`Type.member`]: it.',
        );
    });

    it('leaves code, indexes and task-list boxes alone', () => {
        expect(nativeDocLinks('Reads `keys[keyAlias]` and out[i].')).toBe(
            'Reads `keys[keyAlias]` and out[i].',
        );
        expect(
            nativeDocLinks('```kotlin\nval x = arr[index]\n```\nSee [A].'),
        ).toBe('```kotlin\nval x = arr[index]\n```\nSee [`A`].');
        expect(nativeDocLinks('- [x] done\n- [ ] not\n1. [x] first')).toBe(
            '- [x] done\n- [ ] not\n1. [x] first',
        );
    });

    it('takes supertypes from after the colon, never from constructor parameters', () => {
        expect(
            supertypesOf(
                'class A(tier: FfiDeviceTier) : FfiHardwareSigner, B<T>',
            ),
        ).toEqual(['FfiHardwareSigner', 'B']);
        expect(
            supertypesOf(
                'public final class A: FfiHardwareSigner, @unchecked Sendable',
            ),
        ).toEqual(['FfiHardwareSigner', 'Sendable']);
        expect(supertypesOf('class A(seed: ByteArray)')).toEqual([]);
        expect(
            supertypesOf(
                'public final class A<T: Equatable>: FfiHardwareSigner',
            ),
        ).toEqual(['FfiHardwareSigner']);
        expect(
            supertypesOf(
                'class A<T : Any>(x: (T) -> Unit) : FfiHardwareSigner',
            ),
        ).toEqual(['FfiHardwareSigner']);
    });

    it('never inherits a doc from a constructor parameter’s type', () => {
        const bindings = structuredClone(PLATFORM_BINDINGS);
        const adapter = bindings.languages.kotlin.platform.declarations[0];
        // FfiWorkspace has a `create`; the adapter's `create` implements nothing of it.
        adapter.signature =
            'class SoftwareSigner(workspace: FfiWorkspace) : FfiHardwareSigner';
        adapter.members.push({
            kind: 'fun',
            name: 'create',
            signature: 'fun create()',
            doc: '',
            members: [],
        });
        const page = renderBindingsPage(kotlin, bindings);
        const create = page.slice(page.indexOf('id="softwaresigner-create"'));
        expect(create).not.toContain('Create one');
    });

    it('resolves DocC symbol links', () => {
        const page = renderBindingsPage(swift, PLATFORM_BINDINGS);
        expect(page).toContain(
            'A software [`FfiHardwareSigner`](#ffihardwaresigner); see [`assertNonExportable(keyAlias:)`](#softwaresigner-assertnonexportable).',
        );
    });

    it('shows an undocumented override the doc of the member it implements', () => {
        const page = renderBindingsPage(kotlin, PLATFORM_BINDINGS);
        const enroll = page.slice(
            page.indexOf('id="softwaresigner-enroll"'),
            page.indexOf('id="softwaresigner-assertnonexportable"'),
        );
        // The interface's own `Self` is the interface: its member, not the adapter's.
        expect(enroll).toContain(
            'Create the key under `key_alias`, as [`Self::classical_public_key`](#ffihardwaresigner-classicalpublickey) returns it.',
        );
        expect(enroll).toContain(
            'From [`FfiHardwareSigner.enroll`](#ffihardwaresigner-enroll).',
        );
        // A documented override keeps its own doc.
        expect(page).toContain('Always throws.');
        expect(page).not.toMatch(/Always throws\.\s+From/);
    });

    it('adds nothing to a page whose dump carries no adapters', () => {
        expect(renderBindingsPage(kotlin, MINIMAL_BINDINGS)).not.toContain(
            'Platform adapters',
        );
    });

    it('refuses an adapter named like a generated declaration', () => {
        const clash = structuredClone(PLATFORM_BINDINGS);
        clash.languages.kotlin.platform.declarations[0].name = 'FfiWorkspace';
        expect(() => renderBindingsPage(kotlin, clash)).toThrow(
            /share the anchor #ffiworkspace/,
        );
    });
});

describe('renderConventionsPage', () => {
    it('renders the document description as a generated REST page', () => {
        const page = renderConventionsPage(MINIMAL_OPENAPI);
        expect(page).toMatch(/^title: "Conventions"$/m);
        expect(page).toMatch(/^generated:\n {2}surface: "REST API"$/m);
        expect(page).toContain('## Errors');
        expect(page).toContain('[i18n](/design/i18n/)');
    });

    it('refuses a document with no description', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        delete document.info.description;
        expect(() => renderConventionsPage(document)).toThrow(
            /no info\.description/,
        );
    });
});

describe('link rewriting in artifact prose', () => {
    // Both forms are live in the committed OpenAPI document. Rendered unchanged they are
    // three broken links that fail `starlight-links-validator` and the docs build with it.
    it('rewrites a repo-relative design-doc path to its site route', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        document.paths['/v1/auth/login'].post.description =
            'Every rule the [chunk contract](../../../capsule-docs/src/content/docs/design/transfer/upload.md) fixes.';
        const rendered = renderApiPage(
            API_GROUPS.find((entry) => entry.slug === 'auth'),
            bucketOperations(document).get('auth'),
            document,
        );
        expect(rendered).toContain(
            '[chunk contract](/design/transfer/upload/)',
        );
    });

    it('drops a rustdoc intra-doc link and keeps its text', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        document.paths['/v1/auth/login'].post.description =
            'A signature over [`revoke_all_signing_bytes`](capsule_core::crypto::revoke::revoke_all_signing_bytes), in CBOR.';
        const rendered = renderApiPage(
            API_GROUPS.find((entry) => entry.slug === 'auth'),
            bucketOperations(document).get('auth'),
            document,
        );
        expect(rendered).toContain(
            'A signature over `revoke_all_signing_bytes`, in CBOR.',
        );
        expect(rendered).not.toContain('capsule_core::crypto::revoke');
    });

    // A model's own doc comment is as free to cite a design document by repo path, or an
    // item by its rustdoc path, as a handler's is — and the schema appendix is a separate
    // render path that had to be wired up for it.
    it('rewrites links in a schema-level description too', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        document.components.schemas.LoginRequest.description =
            'Shaped by the [chunk contract](../../../capsule-docs/src/content/docs/design/transfer/upload.md) and signed with [`revoke_all_signing_bytes`](capsule_core::crypto::revoke::revoke_all_signing_bytes).';
        const rendered = renderApiPage(
            API_GROUPS.find((entry) => entry.slug === 'auth'),
            bucketOperations(document).get('auth'),
            document,
        );
        expect(rendered).toContain(
            '[chunk contract](/design/transfer/upload/)',
        );
        expect(rendered).toContain('signed with `revoke_all_signing_bytes`.');
        expect(rendered).not.toContain('capsule_core::crypto::revoke');
    });

    it('leaves an absolute URL, a site route, and an anchor alone', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        document.paths['/v1/auth/login'].post.description =
            'See [a](https://example.invalid/x), [b](/design/i18n/), and [c](#later).';
        const rendered = renderApiPage(
            API_GROUPS.find((entry) => entry.slug === 'auth'),
            bucketOperations(document).get('auth'),
            document,
        );
        expect(rendered).toContain('[a](https://example.invalid/x)');
        expect(rendered).toContain('[b](/design/i18n/)');
        expect(rendered).toContain('[c](#later)');
    });
});

describe('groupForPath', () => {
    it('matches the longest prefix, not the first declared', () => {
        expect(groupForPath('/v1/auth/login')?.slug).toBe('auth');
        expect(groupForPath('/v1/albums/{album_id}/ops')?.slug).toBe('albums');
        expect(groupForPath('/s/{opaque_id}/blob/{hash}')?.slug).toBe('shares');
        expect(groupForPath('/d/{opaque_id}')?.slug).toBe('drops');
    });

    it('returns null for a path no group claims', () => {
        expect(groupForPath('/v1/search')).toBe(null);
    });
});

describe('bucketOperations', () => {
    // The gate that keeps the hand-curated navigation honest: a new endpoint family cannot
    // publish unlisted, and cannot silently not publish at all.
    it('fails, naming the operation, when an endpoint matches no group', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        document.paths['/v1/search'] = {
            get: { summary: 'Search', operationId: 'search', responses: {} },
        };
        expect(() => bucketOperations(document)).toThrow(/GET \/v1\/search/);
        expect(() => bucketOperations(document)).toThrow(
            /reference-groups\.mjs/,
        );
    });

    it('buckets every operation exactly once', () => {
        const buckets = bucketOperations(MINIMAL_OPENAPI);
        const total = [...buckets.values()].reduce(
            (sum, operations) => sum + operations.length,
            0,
        );
        expect(total).toBe(3);
        expect(buckets.get('auth')?.[0].operationId).toBe('login_user');
    });

    it('orders operations within a group by path, then by method', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        document.paths['/v1/auth/aaa'] = {
            post: { summary: 'a', operationId: 'a', responses: {} },
            get: { summary: 'b', operationId: 'b', responses: {} },
        };
        const auth = bucketOperations(document).get('auth');
        expect(
            auth.map((operation) => `${operation.method} ${operation.path}`),
        ).toEqual([
            'GET /v1/auth/aaa',
            'POST /v1/auth/aaa',
            'POST /v1/auth/login',
        ]);
    });
});

describe('readOpenApiDocument', () => {
    it('names the missing artifact rather than emitting a stub page', () => {
        expect(() => readOpenApiDocument(root)).toThrow(
            /capsule-server\/openapi\.json/,
        );
    });

    it('refuses a document that is not OpenAPI 3.2', () => {
        writeOpenApi({ ...MINIMAL_OPENAPI, openapi: '3.1.0' });
        expect(() => readOpenApiDocument(root)).toThrow(/3\.2/);
    });

    // This renderer shows one body per carrier. Picking the first of several silently would
    // document an endpoint that also accepts CBOR as accepting only JSON.
    it('refuses a carrier offering more than one media type, naming the operation', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        document.paths['/v1/auth/login'].post.requestBody.content[
            'application/cbor'
        ] = { schema: { $ref: '#/components/schemas/LoginRequest' } };
        writeOpenApi(document);
        expect(() => readOpenApiDocument(root)).toThrow(
            /POST \/v1\/auth\/login/,
        );
        expect(() => readOpenApiDocument(root)).toThrow(/media types/);
    });

    it('refuses a multi-media-type response too', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        document.paths['/v1/version'].get.responses[200].content[
            'application/cbor'
        ] = { schema: { $ref: '#/components/schemas/VersionResponse' } };
        writeOpenApi(document);
        expect(() => readOpenApiDocument(root)).toThrow(/GET \/v1\/version/);
        expect(() => readOpenApiDocument(root)).toThrow(/response 200/);
    });

    // A property table cannot express a union or an intersection, so a composed schema
    // would render as an empty or a half-true model.
    it.each(['oneOf', 'allOf', 'anyOf'])(
        'refuses a schema composed with %s, naming the schema',
        (keyword) => {
            const document = structuredClone(MINIMAL_OPENAPI);
            document.components.schemas.TokenResponse = {
                title: 'TokenResponse',
                [keyword]: [
                    { $ref: '#/components/schemas/VersionResponse' },
                    { type: 'object' },
                ],
            };
            writeOpenApi(document);
            expect(() => readOpenApiDocument(root)).toThrow(/TokenResponse/);
            expect(() => readOpenApiDocument(root)).toThrow(
                new RegExp(keyword),
            );
        },
    );

    // Checking only the root is the shape of the bug it prevents: a composition one level
    // down falls through `typeOf` to `object` and renders as a row claiming the field is a
    // plain object — a confident lie about a union.
    it.each(['properties.choice', 'items', 'additionalProperties'])(
        'refuses a composition nested at %s, naming the schema and the path',
        (where) => {
            const document = structuredClone(MINIMAL_OPENAPI);
            const composed = {
                oneOf: [{ type: 'string' }, { type: 'integer' }],
            };
            const target = { type: 'object', title: 'TokenResponse' };
            if (where === 'properties.choice') {
                target.properties = { choice: composed };
            } else if (where === 'items') {
                target.items = composed;
            } else {
                target.additionalProperties = composed;
            }
            document.components.schemas.TokenResponse = target;
            writeOpenApi(document);
            expect(() => readOpenApiDocument(root)).toThrow(/TokenResponse/);
            expect(() => readOpenApiDocument(root)).toThrow(/oneOf/);
        },
    );

    // OpenAPI 3.1 has no `nullable`, so every `Option<T>` over a struct is spelled as a
    // union with `null`. That is a composition by the letter and not by intent: one real
    // branch flattens to a property table perfectly well. `AuthEndpointsResponse.oidc` was
    // the first to reach the generator, and refusing it would have meant no REST reference
    // at all for a document the server emits correctly.
    it.each(['anyOf', 'oneOf'])(
        'accepts an optional object spelled as %s with null',
        (keyword) => {
            const document = structuredClone(MINIMAL_OPENAPI);
            document.components.schemas.TokenResponse = {
                title: 'TokenResponse',
                type: 'object',
                properties: {
                    maybe: {
                        [keyword]: [
                            { $ref: '#/components/schemas/VersionResponse' },
                            { type: 'null' },
                        ],
                    },
                },
            };
            writeOpenApi(document);
            expect(() => readOpenApiDocument(root)).not.toThrow();
        },
    );

    // The narrowness is the point: dropping the null arm must not become "drop any arm".
    it('still refuses a union of two real branches beside null', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        document.components.schemas.TokenResponse = {
            title: 'TokenResponse',
            type: 'object',
            properties: {
                choice: {
                    anyOf: [
                        { type: 'string' },
                        { type: 'integer' },
                        { type: 'null' },
                    ],
                },
            },
        };
        writeOpenApi(document);
        expect(() => readOpenApiDocument(root)).toThrow(/TokenResponse/);
        expect(() => readOpenApiDocument(root)).toThrow(/anyOf/);
    });

    // A genuine union hiding *inside* an optional is still a union.
    it('refuses a composition nested inside a nullable branch', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        document.components.schemas.TokenResponse = {
            title: 'TokenResponse',
            type: 'object',
            properties: {
                maybe: {
                    anyOf: [
                        {
                            type: 'object',
                            properties: {
                                choice: {
                                    oneOf: [
                                        { type: 'string' },
                                        { type: 'integer' },
                                    ],
                                },
                            },
                        },
                        { type: 'null' },
                    ],
                },
            },
        };
        writeOpenApi(document);
        expect(() => readOpenApiDocument(root)).toThrow(/TokenResponse/);
        expect(() => readOpenApiDocument(root)).toThrow(/oneOf/);
    });

    // A `$ref` is scanned on the target's own pass. Following it would report the same
    // composition once per reference, under whichever name was scanned first.
    it('reports a composed schema once, under its own name', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        document.components.schemas.TokenKind = {
            title: 'TokenKind',
            oneOf: [{ type: 'string' }, { type: 'integer' }],
        };
        writeOpenApi(document);
        expect(() => readOpenApiDocument(root)).toThrow(/schema TokenKind/);
    });

    it('accepts the committed document', () => {
        expect(() =>
            readOpenApiDocument(
                resolve(dirname(fileURLToPath(import.meta.url)), '..', '..'),
            ),
        ).not.toThrow();
    });
});

describe('renderApiPage', () => {
    const group = API_GROUPS.find((entry) => entry.slug === 'auth');

    function page() {
        return renderApiPage(
            group,
            bucketOperations(MINIMAL_OPENAPI).get('auth'),
            MINIMAL_OPENAPI,
        );
    }

    it('renders the method pill and path as the operation heading', () => {
        expect(page()).toContain(
            '## <span class="api-method" data-method="post">POST</span> /v1/auth/login',
        );
    });

    it('lays each operation out as reference beside an examples panel', () => {
        const rendered = page();
        const main = rendered.indexOf('<div class="api-op-main">');
        const panel = rendered.indexOf('<div class="api-op-panel">');
        expect(main).toBeGreaterThan(-1);
        expect(panel).toBeGreaterThan(main);
        expect(rendered).toContain('```sh title="Request"');
        expect(rendered).toMatch(/```json title="200 · application\/json"/);
    });

    it('lists parameters and responses as fields, with an unescaped nullable type', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        document.paths['/v1/auth/login'].post.parameters = [
            {
                in: 'query',
                name: 'cursor',
                schema: { type: ['string', 'null'] },
                description: 'Where to resume.',
            },
        ];
        const rendered = renderApiPage(
            group,
            bucketOperations(document).get('auth'),
            document,
        );
        expect(rendered).toContain(
            '<div class="api-fields" data-label="Parameters">',
        );
        expect(rendered).toContain(
            '- `cursor` <span class="api-meta">query</span> <span class="api-meta">`string | null`</span>',
        );
        expect(rendered).toContain(
            '<div class="api-fields" data-label="Responses">',
        );
        expect(rendered).toMatch(
            /- <span class="api-status" data-class="2xx">200<\/span>/,
        );
    });

    it('escapes a bare tag and a leading block marker in a field description', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        document.paths['/v1/auth/login'].post.parameters = [
            {
                in: 'header',
                name: 'X-Nonce',
                schema: { type: 'string' },
                description: '# Carries <nonce>, not `Option<String>`.',
            },
        ];
        const rendered = renderApiPage(
            group,
            bucketOperations(document).get('auth'),
            document,
        );
        expect(rendered).toContain(
            '  \\# Carries &lt;nonce>, not `Option<String>`.',
        );
    });

    it('keeps every field list loose, so each entry is a paragraph', () => {
        const fields = page()
            .split('<div class="api-fields"')
            .slice(1)
            .map((block) => block.split('</div>')[0]);
        expect(fields.length).toBeGreaterThan(0);
        for (const block of fields) {
            expect(block).not.toMatch(/\n- [^\n]*\n- /);
        }
    });

    it('lists the schema appendix in the index, since the page has no table of contents', () => {
        const rendered = page();
        const index = rendered.slice(
            rendered.indexOf('<nav class="api-index"'),
            rendered.indexOf('</nav>'),
        );
        expect(index).toContain('[`LoginRequest`](#loginrequest)');
    });

    it('opens with an operation index linking to each operation', () => {
        const rendered = page();
        const index = rendered.indexOf('<nav class="api-index"');
        expect(index).toBeGreaterThan(-1);
        expect(index).toBeLessThan(rendered.indexOf('<div class="api-op"'));
        const anchor = operationAnchor('POST', '/v1/auth/login');
        expect(anchor).toBe('post-v1authlogin');
        expect(rendered).toContain(`](#${anchor})`);
        expect(headingAnchors(rendered).has(anchor)).toBe(true);
    });

    it('marks the page generated, with a download link and no table of contents', () => {
        const rendered = page();
        expect(rendered).toMatch(/^tableOfContents: false$/m);
        expect(rendered).toMatch(/^generated:\n {2}surface: "REST API"$/m);
        expect(rendered).toContain(`  download: "${OPENAPI_DOWNLOAD}"`);
    });

    // `openapi.json` really does carry `# Two statuses, because there are two outcomes`.
    // Interpolated unchanged it is a second h1 on the page.
    it('demotes a heading inside an operation description', () => {
        const rendered = page();
        expect(rendered).toContain(
            '#### Two statuses, because there are two outcomes',
        );
        const body = rendered.split('\n---\n').slice(1).join('\n---\n');
        expect(body.split('\n').filter((line) => /^# /.test(line))).toEqual([]);
    });

    it('says which operations require authentication', () => {
        expect(page()).toMatch(/[Bb]earer/);
    });

    it('renders the request body schema and its fields', () => {
        const rendered = page();
        expect(rendered).toContain('LoginRequest');
        expect(rendered).toContain('`email`');
        expect(rendered).toContain('The account email.');
    });

    it('escapes a pipe inside a schema description', () => {
        expect(page()).toContain('Gates nothing \\| really.');
    });

    // Every use of a type is a table cell, so an unescaped separator opens a fourth column
    // and shifts the row — `device_id` in the committed document is exactly this shape.
    it('renders a nullable union as an escaped type, not as [object Object]', () => {
        const rendered = page();
        expect(rendered).not.toContain('[object Object]');
        expect(rendered).toContain('`string \\| null`');
        expect(rendered).not.toContain('`string | null`');
    });

    it('keeps every table row at the width of its header', () => {
        for (const line of page().split('\n')) {
            if (!line.startsWith('|')) continue;
            // A cell may legitimately contain an escaped pipe; an unescaped one is a column.
            expect(columnsOf(line)).toBeLessThanOrEqual(6);
        }
    });

    // Both escaping paths, fed a backslash that already precedes a pipe: a description cell,
    // and a type rendered into a code span. Escaping the pipe again would turn `\|` into
    // `\\|` — an escaped backslash, then a column separator.
    it('keeps a backslash before a pipe from opening a column', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        const properties = document.components.schemas.LoginRequest.properties;
        properties.email.description = 'Matches a\\|b, and c \\ d.';
        properties.odd = { $ref: '#/components/schemas/Odd\\|Name' };
        const rendered = renderApiPage(
            group,
            bucketOperations(document).get('auth'),
            document,
        );
        expect(rendered).toContain('Matches a\\|b, and c \\ d.');
        expect(rendered).toContain('[`Odd\\|Name`]');
        expect(rendered).not.toContain('\\\\|');
        const rows = rendered
            .split('\n')
            .filter(
                (line) =>
                    line.startsWith('|') &&
                    (line.includes('a\\|b') || line.includes('Odd')),
            );
        expect(rows.length).toBeGreaterThanOrEqual(2);
        for (const line of rows) {
            // The property table: field, type, description.
            expect(columnsOf(line)).toBe(5);
        }
    });

    it('resolves a $ref one level and links deeper refs to their anchor', () => {
        const rendered = renderApiPage(
            API_GROUPS.find((entry) => entry.slug === 'version'),
            bucketOperations(MINIMAL_OPENAPI).get('version'),
            MINIMAL_OPENAPI,
        );
        expect(rendered).toContain('VersionResponse');
        expect(rendered).toContain('Lowest supported.');
    });

    it('lists responses in ascending status order', () => {
        const rendered = page();
        expect(rendered.indexOf('data-class="2xx">200<')).toBeLessThan(
            rendered.indexOf('data-class="4xx">401<'),
        );
    });

    it('renders a path parameter', () => {
        const rendered = renderApiPage(
            API_GROUPS.find((entry) => entry.slug === 'albums'),
            bucketOperations(MINIMAL_OPENAPI).get('albums'),
            MINIMAL_OPENAPI,
        );
        expect(rendered).toContain('`album_id`');
        expect(rendered).toContain("The album's identifier.");
    });

    it('opens with frontmatter the content schema accepts', () => {
        const rendered = page();
        expect(rendered.startsWith('---\n')).toBe(true);
        expect(rendered).toMatch(/^generated:$/m);
        expect(rendered).not.toMatch(/^audit:/m);
        expect(rendered).toMatch(/^title: "[^"]+"$/m);
    });

    it('emits only anchors its own headings answer', () => {
        const rendered = page();
        const anchors = headingAnchors(rendered);
        const linked = [...rendered.matchAll(/\]\(#([^)]+)\)/g)].map(
            (match) => match[1],
        );
        expect(linked.length).toBeGreaterThan(0);
        for (const anchor of linked) {
            expect(anchors.has(anchor)).toBe(true);
        }
    });

    it('ends with exactly one newline and no run of blank lines', () => {
        const rendered = page();
        expect(rendered.endsWith('\n')).toBe(true);
        expect(rendered.endsWith('\n\n')).toBe(false);
        expect(rendered).not.toMatch(/\n{3,}/);
    });
});

describe('the schema appendix', () => {
    // The depth bound and the cycle guard interact. Keyed on "seen at all", the answer
    // depends on traversal order: reach a model at depth 2 first and its children are cut
    // by the bound, and the later path that reaches it at depth 1 is then refused as
    // already-seen. Keyed on the shallowest depth, both paths get their chance.
    it('expands a model when a shallower path reaches it after a deeper one', () => {
        const document = structuredClone(MINIMAL_OPENAPI);
        const schemas = document.components.schemas;
        schemas.Leaf = {
            type: 'object',
            title: 'Leaf',
            properties: {
                mark: { type: 'string', description: 'The leaf mark.' },
            },
        };
        // A chain long enough that the deep path runs past MAX_SCHEMA_DEPTH exactly at
        // `Tail`, so `Leaf` is out of reach along it.
        schemas.Tail = {
            type: 'object',
            title: 'Tail',
            properties: { leaf: { $ref: '#/components/schemas/Leaf' } },
        };
        for (const [name, next] of [
            ['Link3', 'Tail'],
            ['Link2', 'Link3'],
            ['Link1', 'Link2'],
        ]) {
            schemas[name] = {
                type: 'object',
                title: name,
                properties: { next: { $ref: `#/components/schemas/${next}` } },
            };
        }
        // Walked first (`requestBody` before `responses`): reaches `Tail` too deep to
        // expand it. The response then reaches the same name at depth 0.
        schemas.LoginRequest.properties.deep = {
            $ref: '#/components/schemas/Link1',
        };
        document.paths['/v1/auth/login'].post.responses[200].content[
            'application/json'
        ].schema = { $ref: '#/components/schemas/Tail' };

        const rendered = renderApiPage(
            API_GROUPS.find((entry) => entry.slug === 'auth'),
            bucketOperations(document).get('auth'),
            document,
        );
        expect(rendered).toContain('### Tail');
        expect(rendered).toContain('### Leaf');
        expect(rendered).toContain('The leaf mark.');
    });

    // The concrete instance of that bug in the committed document: `WireBlobRole` is
    // reachable from `/reference/api/sync/` and was named on the page while defined nowhere.
    it('documents every model the committed sync page links to', () => {
        const repoRoot = resolve(
            dirname(fileURLToPath(import.meta.url)),
            '..',
            '..',
        );
        const document = readOpenApiDocument(repoRoot);
        const group = API_GROUPS.find((entry) => entry.slug === 'sync');
        const rendered = renderApiPage(
            group,
            bucketOperations(document).get('sync'),
            document,
        );
        expect(rendered).toContain('### WireBlobRole');
        const headings = headingAnchors(rendered);
        for (const [, anchor] of rendered.matchAll(/\]\(#([^)]+)\)/g)) {
            expect(headings.has(anchor)).toBe(true);
        }
    });
});

describe('the committed artifacts', () => {
    // The assertion about *this repository* rather than about the generator: every
    // operation the server declares reaches a page. A group table that quietly stopped
    // covering a family would fail here as well as in `bucketOperations`.
    const repoRoot = resolve(
        dirname(fileURLToPath(import.meta.url)),
        '..',
        '..',
    );

    it('bucket every declared operation into a group', () => {
        const document = readOpenApiDocument(repoRoot);
        const declared = Object.entries(document.paths).flatMap(([, item]) =>
            Object.keys(item).filter((key) => METHODS.has(key)),
        );
        const buckets = bucketOperations(document);
        const bucketed = [...buckets.values()].reduce(
            (sum, operations) => sum + operations.length,
            0,
        );
        expect(bucketed).toBe(declared.length);
        expect(bucketed).toBeGreaterThan(50);
    });

    // Renders into a temp root seeded from the two committed artifacts, never into the
    // working tree. `check-docs` runs `test-docs` and `build-docs` in parallel, and
    // `generate` clears its output directories before writing: generating into the real
    // tree races the Astro build reading it, which fails intermittently and only under the
    // gate. The artifacts are the committed ones, so the assertion is still about this
    // repository.
    it('generate one page per group, the CLI page, and the SDK pages', () => {
        for (const artifact of [
            CLI_SURFACE,
            OPENAPI_DOCUMENT,
            BINDINGS_SURFACE,
            WASM_SURFACE,
            METADATA_SCHEMA,
        ]) {
            mkdirSync(dirname(join(root, artifact)), { recursive: true });
            copyFileSync(join(repoRoot, artifact), join(root, artifact));
        }

        const written = generate(root);

        expect(written).toContain(
            'capsule-docs/src/content/docs/reference/cli/commands.md',
        );
        for (const group of API_GROUPS) {
            expect(written).toContain(
                `capsule-docs/src/content/docs/reference/api/${group.slug}.md`,
            );
        }
        // Every page the run reported is a page it actually wrote, under the temp root.
        for (const path of written) {
            expect(existsSync(join(root, path))).toBe(true);
        }
        const generatedSdk = SDK_PAGES.filter((page) => page.artifact !== null);
        expect(written).toContain(
            'capsule-docs/src/content/docs/reference/api/conventions.md',
        );
        expect(written).toContain(
            'capsule-docs/src/content/docs/reference/metadata.md',
        );
        // The CLI, conventions and metadata pages, one page per group, and the SDK pages.
        expect(written).toHaveLength(
            API_GROUPS.length + 3 + generatedSdk.length,
        );
    });

    // The verbs the native clients drive, and the browser module's two halves, reach their
    // pages: an artifact that parsed but lost them would otherwise publish looking whole.
    it('carry the surfaces the clients consume', () => {
        const bindings = readBindingsSurface(repoRoot);
        for (const language of ['swift', 'kotlin']) {
            const names = bindings.languages[language].declarations.map(
                (declaration) => declaration.name,
            );
            expect(names).toEqual(
                expect.arrayContaining([
                    'FfiCapsuleClient',
                    'FfiSession',
                    'FfiWorkspace',
                    'evaluateAlerts',
                ]),
            );
        }
        // The adapters the apps construct, beside the interfaces they implement.
        const adapters = (language) =>
            bindings.languages[language].platform.declarations.map(
                (declaration) => declaration.name,
            );
        expect(adapters('kotlin')).toEqual(
            expect.arrayContaining(['StrongBoxSigner', 'SoftwareSigner']),
        );
        expect(adapters('swift')).toEqual(
            expect.arrayContaining(['SecureEnclaveSigner', 'SoftwareSigner']),
        );
        const wasm = readWasmSurface(repoRoot).map(
            (declaration) => declaration.name,
        );
        expect(wasm).toEqual(
            expect.arrayContaining([
                'openShareMetadata',
                'sealDrop',
                'ShareScope',
            ]),
        );
    });
});

describe('tidyBlankLines, through the pages that use it', () => {
    // A blank run inside a fenced example is part of the example. A whole-document collapse
    // has the generator quietly editing the code it is quoting.
    it('keeps a blank run inside a fenced example', () => {
        const surface = structuredClone(MINIMAL_CLI);
        surface.subcommands[0].long_about =
            'Example:\n\n```sh\ncapsule import a\n\n\ncapsule import b\n```';
        expect(renderCliPage(surface)).toContain(
            'capsule import a\n\n\ncapsule import b',
        );
    });
});

describe('exampleFor', () => {
    const document = {
        components: {
            schemas: {
                Leaf: {
                    type: 'object',
                    properties: { id: { type: 'string', format: 'uuid' } },
                },
                Loop: {
                    type: 'object',
                    properties: {
                        next: { $ref: '#/components/schemas/Loop' },
                    },
                },
            },
        },
    };

    it('prefers the document: example, then default, then the first enum member', () => {
        expect(exampleFor({ type: 'string', example: 'x' }, document)).toBe(
            'x',
        );
        expect(exampleFor({ type: 'integer', default: 7 }, document)).toBe(7);
        expect(exampleFor({ type: 'string', enum: ['a', 'b'] }, document)).toBe(
            'a',
        );
    });

    it('fills every type with a placeholder of the right shape', () => {
        expect(exampleFor({ type: 'string' }, document)).toBe('string');
        expect(exampleFor({ type: 'integer' }, document)).toBe(0);
        expect(exampleFor({ type: 'integer', minimum: 1 }, document)).toBe(1);
        expect(exampleFor({ type: 'boolean' }, document)).toBe(true);
        expect(
            exampleFor({ type: 'string', format: 'date-time' }, document),
        ).toBe('2026-01-01T00:00:00Z');
        expect(
            exampleFor(
                { type: 'string', pattern: '^[0-9]{4}-[0-9]{2}-[0-9]{2}$' },
                document,
            ),
        ).toBe('2026-01-01');
        expect(
            exampleFor({ type: 'array', items: { type: 'integer' } }, document),
        ).toEqual([0]);
    });

    it('follows a reference and takes the non-null arm of a nullable', () => {
        expect(
            exampleFor({ $ref: '#/components/schemas/Leaf' }, document),
        ).toEqual({ id: '01890a5d-ac96-774b-bcce-b302099a8057' });
        expect(exampleFor({ type: ['string', 'null'] }, document)).toBe(
            'string',
        );
        expect(
            exampleFor(
                {
                    anyOf: [
                        { $ref: '#/components/schemas/Leaf' },
                        { type: 'null' },
                    ],
                },
                document,
            ),
        ).toEqual({ id: '01890a5d-ac96-774b-bcce-b302099a8057' });
    });

    it('stops a self-reference at the schema depth bound', () => {
        let value = exampleFor({ $ref: '#/components/schemas/Loop' }, document);
        let depth = 0;
        while (value && typeof value === 'object' && 'next' in value) {
            value = value.next;
            depth += 1;
        }
        // The same depth the schema appendix expands to: a model reached at depth 4 is
        // documented, so its example is filled in, and nothing past it is.
        expect(value).toEqual({});
        expect(depth).toBe(5);
    });
});

describe('curlExample', () => {
    it('carries the bearer, required headers and query, and a JSON body', () => {
        const command = curlExample(
            {
                method: 'POST',
                path: '/v1/things',
                operation: {
                    security: [{ bearer: [] }],
                    parameters: [
                        {
                            in: 'header',
                            name: 'X-Capsule-Protocol',
                            required: true,
                            schema: {
                                type: 'string',
                                pattern: '^[0-9]{4}-[0-9]{2}-[0-9]{2}$',
                            },
                        },
                        {
                            in: 'query',
                            name: 'direction',
                            required: true,
                            schema: { type: 'string' },
                        },
                        {
                            in: 'query',
                            name: 'cursor',
                            schema: { type: 'string' },
                        },
                    ],
                    requestBody: {
                        content: {
                            'application/json': {
                                schema: {
                                    type: 'object',
                                    properties: {
                                        note: {
                                            type: 'string',
                                            example: "it's",
                                        },
                                    },
                                },
                            },
                        },
                    },
                },
            },
            { components: { schemas: {} } },
        );
        expect(command).toContain(
            "curl -X POST 'https://capsule.example/v1/things?direction=DIRECTION'",
        );
        // Double quotes, so the shell expands the token.
        expect(command).toContain('-H "Authorization: Bearer $TOKEN"');
        expect(command).toContain("-H 'X-Capsule-Protocol: 2026-01-01'");
        expect(command).toContain("-H 'Content-Type: application/json'");
        expect(command).toContain(`"note": "it'\\''s"`);
        expect(command).not.toContain('cursor');
    });

    it('fills path parameters and sends HEAD with -I', () => {
        const command = curlExample(
            {
                method: 'HEAD',
                path: '/v1/upload/{id}',
                operation: {
                    parameters: [
                        {
                            in: 'path',
                            name: 'id',
                            required: true,
                            schema: { type: 'string' },
                        },
                    ],
                },
            },
            { components: { schemas: {} } },
        );
        expect(command).toBe("curl -I 'https://capsule.example/v1/upload/ID'");
    });

    it('sends a non-JSON body from a file', () => {
        const command = curlExample(
            {
                method: 'PATCH',
                path: '/v1/upload/{id}',
                operation: {
                    requestBody: {
                        content: {
                            'application/octet-stream': {
                                schema: { type: 'string' },
                            },
                        },
                    },
                },
            },
            { components: { schemas: {} } },
        );
        expect(command).toContain('--data-binary @body.bin');
    });
});
