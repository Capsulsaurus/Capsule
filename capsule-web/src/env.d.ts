/// <reference types="@rsbuild/core/types" />

interface ImportMetaEnv {
    /** The API's origin. Empty means the origin the bundle is served from. */
    readonly PUBLIC_API_URL?: string;
    /** The origin of the share and drop endpoints; the same origin unless set. */
    readonly PUBLIC_SHARE_URL?: string;
    /** The source this bundle was built from (`src/lib/source.ts`). */
    readonly PUBLIC_SOURCE_URL?: string;
}
