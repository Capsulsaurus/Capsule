/** Where this project's source lives, for a bundle whose builder names no other address. */
const UPSTREAM = 'https://github.com/Capsulsaurus/Capsule';

/**
 * The address of the source this bundle was built from. AGPL section 13 has a modified version offer
 * its users its own source, so an operator who changes the client builds it with
 * `PUBLIC_SOURCE_URL` naming their tree. Anything that is not an `http(s)` address falls back to
 * upstream: the value ends in a link's `href`.
 */
export function sourceUrl(
    configured: string | undefined = import.meta.env.PUBLIC_SOURCE_URL,
): string {
    const url = configured?.trim();
    return url && /^https?:\/\/[^/]/i.test(url) ? url : UPSTREAM;
}
