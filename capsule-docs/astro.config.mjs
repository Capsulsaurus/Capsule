import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { unified } from '@astrojs/markdown-remark';
import starlight from '@astrojs/starlight';
import tailwindcss from '@tailwindcss/vite';
// @ts-check
import { defineConfig } from 'astro/config';
import starlightBlog from 'starlight-blog';
import starlightLinksValidator from 'starlight-links-validator';
import starlightLlmsTxt from 'starlight-llms-txt';
import { referenceSidebar } from './scripts/reference-groups.mjs';
import baseLinks, { releaseSitemap } from './src/lib/base-links.mjs';
import { BLOG_AUTHORS, hasPublishedPost } from './src/lib/blog-posts.mjs';
import { resolveBuildCommit } from './src/lib/build-commit.mjs';
import { pluginLanguageLabel } from './src/lib/code-language.mjs';
import devLayout, { outDirFor } from './src/lib/dev-layout.mjs';
import { designSidebar } from './src/lib/docs-graph.mjs';
import {
    COMPONENTS,
    PAGES,
    REDIRECTS,
    SUBSYSTEMS,
} from './src/lib/docs-map.mjs';
import {
    releasedVersions,
    versionFromBranch,
} from './src/lib/docs-version.mjs';
import {
    LLMS_DETAILS,
    LLMS_PROMOTE,
    LLMS_SETS,
    LLMS_SMALL_EXCLUDE,
} from './src/lib/llms-sets.mjs';
import { starlightLocales } from './src/lib/locales.mjs';
import markdownCacheKey from './src/lib/markdown-cache-key.mjs';
import { sidebarTranslations } from './src/lib/nav-labels.mjs';
import { installScript as pageTransitionScript } from './src/lib/page-transition.mjs';
import rehypeNoTranslate from './src/lib/rehype-notranslate.mjs';
import remarkBackground from './src/lib/remark-background.mjs';
import remarkKeyTree from './src/lib/remark-key-tree.mjs';
import remarkLibraryLinks from './src/lib/remark-library-links.mjs';
import remarkLinkTitles from './src/lib/remark-link-titles.mjs';
import remarkMermaid from './src/lib/remark-mermaid.mjs';
import remarkReferences from './src/lib/remark-references.mjs';
import remarkRules from './src/lib/remark-rules.mjs';
import remarkSize from './src/lib/remark-size.mjs';
import remarkSource from './src/lib/remark-source.mjs';
import remarkTerms from './src/lib/remark-terms.mjs';
import remarkTestNames from './src/lib/remark-test-names.mjs';

// A production build includes the blog (routes, header link, RSS, sitemap,
// footer link) only once a post is published, so no reader lands on an empty
// index. `astro dev` always includes it, so a draft previews in the blog
// layout. Read once at startup: restart the dev server after publishing.
const blogIsLive =
    !process.argv.includes('build') ||
    hasPublishedPost(
        fileURLToPath(new URL('./src/content/docs/blog/', import.meta.url)),
    );

// The commit this build was made from, shown in the footer. `null` (and no
// footer segment) when neither the host nor git names one.
const buildCommit = resolveBuildCommit(process.env, () => {
    try {
        return execFileSync('git', ['rev-parse', 'HEAD'], {
            encoding: 'utf8',
            stdio: ['ignore', 'pipe', 'ignore'],
        });
    } catch {
        return null;
    }
});

/** @param {string} path Relative to this file. */
const read = (path) => readFileSync(new URL(path, import.meta.url), 'utf8');

// Which docs version this build is. Cloudflare Pages names the branch it
// builds: `docs/vX.Y` is release X.Y, under /v/X.Y/; `master` is under /v/dev/
// once versions.json records a release; anything else is at /. See
// src/lib/docs-version.mjs.
const docsVersion = versionFromBranch(
    process.env.CF_PAGES_BRANCH,
    releasedVersions(JSON.parse(read('./public/versions.json'))),
);

// The exact release a release build documents (`X.Y.Z`): its tree is the
// release commit's, so the workspace version is the release.
const docsRelease =
    docsVersion.version === null
        ? null
        : (/^version = "(.+)"$/m.exec(read('../Cargo.toml'))?.[1] ?? null);
if (
    docsVersion.version !== null &&
    !docsRelease?.startsWith(`${docsVersion.version}.`)
) {
    throw new Error(
        `docs/v${docsVersion.version} holds the tree of ${docsRelease}`,
    );
}

// https://astro.build/config
export default defineConfig({
    site: 'https://capsule.justinchung.net', // TODO: Get domain later
    base: docsVersion.base,
    outDir: outDirFor(docsVersion.base),
    // Retired pages; their content moved to the targets or into code docs.
    redirects: REDIRECTS,
    // Astro 7 deprecates the top-level `markdown.*Plugins` keys; plugins are
    // passed to the unified processor directly. See each plugin's header.
    markdown: {
        processor: unified({
            // An empty-text site link renders its target's title or heading.
            remarkPlugins: [
                // ```mermaid fences compile to themed inline SVG.
                remarkMermaid,
                // :rule[…] and :adr[…]. Before the titles: a rule is labelled
                // like any site link.
                [
                    remarkReferences,
                    {
                        contentDir: fileURLToPath(
                            new URL('./src/content/docs/', import.meta.url),
                        ),
                        root: fileURLToPath(new URL('..', import.meta.url)),
                    },
                ],
                [
                    remarkLinkTitles,
                    {
                        contentDir: fileURLToPath(
                            new URL('./src/content/docs/', import.meta.url),
                        ),
                    },
                ],
                // ::source{…} and :source[…] show an item from the code itself,
                // and `file.rs::test` links the test.
                [
                    remarkSource,
                    { root: fileURLToPath(new URL('..', import.meta.url)) },
                ],
                [
                    remarkTestNames,
                    { root: fileURLToPath(new URL('..', import.meta.url)) },
                ],
                // :size[…] is a length read from the code.
                [
                    remarkSize,
                    { root: fileURLToPath(new URL('..', import.meta.url)) },
                ],
                // :::key-tree is a nested list whose entries open.
                remarkKeyTree,
                // :::background[…] folds what a reader may already know.
                remarkBackground,
                // The first mention of each library links its source repo,
                // and of each standard the document that defines it.
                remarkLibraryLinks,
                remarkTerms,
                // :::rules blocks. Last: it reads labels the others leave alone.
                remarkRules,
            ],
            // Opts technical terms out of browser/machine auto-translation.
            rehypePlugins: [rehypeNoTranslate],
        }),
    },
    integrations: [
        // Re-renders every page when the Markdown pipeline changes: hashes
        // this config's local imports (the plugins among them) and the
        // lockfile into the config Astro compares to its content store.
        markdownCacheKey({
            entries: [new URL(import.meta.url)],
            extra: [new URL('./bun.lock', import.meta.url)],
        }),
        // Off the root, keeps every built link inside its version.
        baseLinks({ base: docsVersion.base, release: docsRelease }),
        starlight({
            title: 'Capsule',
            description:
                'An open-source, end-to-end encrypted photo library: organization that runs on your devices, a server that holds no keys, and sharing designed to span servers.',
            favicon: '/favicon.svg',
            social: [
                {
                    icon: 'github',
                    label: 'GitHub',
                    href: 'https://github.com/Capsulsaurus/Capsule',
                },
            ],
            // A release is frozen: there is nothing on it to edit.
            ...(docsVersion.version === null
                ? {
                      editLink: {
                          baseUrl:
                              'https://github.com/Capsulsaurus/Capsule/tree/master/capsule-docs',
                      },
                  }
                : {}),
            // Every code block names its language in its corner.
            expressiveCode: { plugins: [pluginLanguageLabel()] },
            components: {
                // Renders the computed audit status as a title badge, with the
                // commit and date of the page's last audit.
                PageTitle: './src/components/PageTitle.astro',
                // Adds "Suggest a change" beside the edit link.
                EditLink: './src/components/EditLink.astro',
                // Keeps the groups around the current page open.
                Sidebar: './src/components/Sidebar.astro',
                // Says when the version being read is not the newest release.
                Banner: './src/components/VersionBanner.astro',
                // Appends the site footer (links, licence) to every page.
                Footer: './src/components/Footer.astro',
                // The header: wordmark, section links, GitHub button and the
                // three-way theme toggle. See development/visual-language.md.
                Header: './src/components/Header.astro',
                SiteTitle: './src/components/SiteTitle.astro',
                SocialIcons: './src/components/SocialIcons.astro',
                ThemeSelect: './src/components/ThemeToggle.astro',
                // The preferences row of the narrow-screen menu.
                MobileMenuFooter: './src/components/MobileMenuFooter.astro',
            },
            // English at the root, unprefixed; every other locale under
            // /<key>/ (src/lib/locales.mjs, mirroring locales/config.json).
            // Only the user-facing pages are translated
            // (src/content/docs/<key>/); Starlight serves every other page at
            // the locale's route in English, with its fallback notice.
            defaultLocale: 'root',
            locales: starlightLocales(),
            // Badges every page that is not audited in the sidebar. See src/route-data.ts.
            routeMiddleware: './src/route-data.ts',
            // The top-level group labels carry every locale's rendering
            // (src/lib/nav-labels.mjs); the rest stay English. A page entry
            // takes its label from the page's title, so a translated page
            // names itself.
            sidebar: [
                {
                    label: 'Guides',
                    translations: sidebarTranslations('Guides'),
                    items: [
                        // Each item here is one entry in the navigation menu.
                        { slug: 'guides/getting-started' },
                        { slug: 'guides/local-library' },
                        { slug: 'guides/quick-path' },
                        { slug: 'guides/user-guide' },
                        { slug: 'guides/self-hosting' },
                        { slug: 'guides/google-photos-migration' },
                        { slug: 'guides/troubleshooting' },
                    ],
                },
                {
                    label: 'Design',
                    translations: sidebarTranslations('Design'),
                    // Generated from src/lib/docs-map.mjs.
                    items: designSidebar({
                        components: COMPONENTS,
                        subsystems: SUBSYSTEMS,
                        pages: PAGES,
                    }),
                },
                {
                    label: 'Development',
                    translations: sidebarTranslations('Development'),
                    items: [{ autogenerate: { directory: 'development' } }],
                },
                {
                    // Hand-curated, not autogenerated: generated reference pages must not
                    // determine navigation order. See design/developer-docs.md.
                    //
                    // Curated in `scripts/reference-groups.mjs` rather than inline, because
                    // the generator reads the same list to decide which pages exist. One
                    // edit moves a page and its navigation entry together, and a group
                    // with navigation but no page is not expressible.
                    label: 'Reference',
                    translations: sidebarTranslations('Reference'),
                    items: referenceSidebar(),
                },
            ],
            customCss: ['./src/styles/global.css'],
            // Plays the page transition in reverse on a step back through
            // history (src/styles/motion.css). Inline and classic, so it is
            // listening before the new page's first render.
            head: [{ tag: 'script', content: pageTransitionScript() }],
            plugins: [
                ...(blogIsLive
                    ? [
                          starlightBlog({
                              title: 'Blog',
                              // The header's own section links carry Blog
                              // (src/lib/site-nav.mjs), so the plugin adds none.
                              navigation: 'none',
                              metrics: { readingTime: true },
                              postCount: 10,
                              recentPostCount: 5,
                              authors: BLOG_AUTHORS,
                          }),
                      ]
                    : []),
                // `/llms.txt` and its plain-text bundles, so an LLM agent reads
                // the docs without crawling HTML. Sets: src/lib/llms-sets.mjs.
                // In every version: the root's /llms.txt is the newest
                // release's. base-links.mjs rebases the bundles.
                starlightLlmsTxt({
                    projectName: 'Capsule',
                    details: LLMS_DETAILS,
                    customSets: LLMS_SETS,
                    exclude: LLMS_SMALL_EXCLUDE,
                    promote: LLMS_PROMOTE,
                    // One setting for llms-small and the topic sets: keep line
                    // breaks so headings, lists and tables stay parseable.
                    minify: { whitespace: false },
                    // Heading anchors would read "Section titled …" after
                    // every heading.
                    customSelectors: { all: ['.sl-anchor-link'] },
                }),
                // Feature cards on the front page link into the design docs.
                // Only at the root, which is how CI builds. Elsewhere links are
                // rebased only after the build, and the commit is one whose CI
                // build already validated it.
                ...(docsVersion.base === '/'
                    ? [
                          starlightLinksValidator({
                              components: [['Feature', 'href']],
                              // Served by the Pages Functions (functions/).
                              exclude: ['/rustdoc/**', '/v/**'],
                              // A locale serves its untranslated pages as
                              // English fallbacks: a link to one is valid,
                              // and its anchors are the English page's.
                              errorOnFallbackPages: false,
                              // A translated page may link an English page
                              // on purpose (src/lib/remark-link-titles.mjs).
                              errorOnInconsistentLocale: false,
                          }),
                      ]
                    : []),
            ],
        }),
        // After Starlight, whose sitemap is written by then.
        releaseSitemap({ base: docsVersion.base, release: docsRelease }),
        // After Starlight: the 404 page and robots.txt are written by then.
        devLayout({ base: docsVersion.base }),
    ],
    vite: {
        plugins: [tailwindcss()],
        // Read by SiteFooter.astro and HeaderNav.astro, so their Blog links
        // follow the same rule, and the footer names the built commit.
        define: {
            __BLOG_IS_LIVE__: JSON.stringify(blogIsLive),
            __BUILD_COMMIT__: JSON.stringify(buildCommit),
            // The release this build is (`X.Y`), or null for master's docs,
            // and exactly which (`X.Y.Z`).
            __DOCS_VERSION__: JSON.stringify(docsVersion.version),
            __DOCS_RELEASE__: JSON.stringify(docsRelease),
        },
    },
});
