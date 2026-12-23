// The offer of source (AGPL section 13) reaches everyone the client serves: a guest with a share or
// upload link and a person signing in, not only a signed-in user.

import { afterAll, beforeAll, describe, expect, test } from 'bun:test';
import {
    createMemoryHistory,
    createRoute,
    createRouter,
    RouterProvider,
} from '@tanstack/react-router';
import { renderToString } from 'react-dom/server';
import { LocaleSettingsProvider } from '@/i18n/locale-settings';
import { sourceUrl } from '@/lib/source';
import { Route as Root } from '@/routes/__root';

async function render(path: string): Promise<string> {
    const page = createRoute({
        getParentRoute: () => Root,
        path: '$',
        component: () => <p>page</p>,
    });
    const router = createRouter({
        routeTree: Root.addChildren([page]),
        history: createMemoryHistory({ initialEntries: [path] }),
    });
    await router.load();
    return renderToString(
        <LocaleSettingsProvider>
            <RouterProvider router={router} />
        </LocaleSettingsProvider>,
    );
}

describe('the source link', () => {
    // What a browser has and the test runtime lacks: a language list, and an empty token store.
    const languages = Object.getOwnPropertyDescriptor(navigator, 'languages');
    const storage = Object.getOwnPropertyDescriptor(globalThis, 'localStorage');
    const restore = (
        target: object,
        key: string,
        was: PropertyDescriptor | undefined,
    ) =>
        was
            ? Object.defineProperty(target, key, was)
            : Reflect.deleteProperty(target, key);
    beforeAll(() => {
        Object.defineProperty(navigator, 'languages', {
            configurable: true,
            value: ['en'],
        });
        Object.defineProperty(globalThis, 'localStorage', {
            configurable: true,
            value: { getItem: () => null },
        });
    });
    afterAll(() => {
        restore(navigator, 'languages', languages);
        restore(globalThis, 'localStorage', storage);
    });

    for (const path of ['/s/opaque', '/u/opaque', '/login']) {
        test(`is on ${path} and sends no referrer`, async () => {
            const html = await render(path);
            const link = html.match(/<a [^>]*referrerPolicy[^>]*>/i)?.[0] ?? '';
            expect(link).toContain(`href="${sourceUrl()}"`);
            expect(link).toContain('rel="noopener noreferrer"');
        });
    }
});
