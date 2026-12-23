import { FormattedMessage } from 'react-intl';
import { sourceUrl } from '@/lib/source';

/**
 * The offer of source that AGPL section 13 asks for, on every page, a guest's included. No referrer
 * goes with it: the address of a share page names the share.
 */
export function SourceLink() {
    return (
        <footer className="px-4 py-3 text-center text-xs text-muted-foreground">
            <a
                href={sourceUrl()}
                target="_blank"
                rel="noopener noreferrer"
                referrerPolicy="no-referrer"
                className="underline underline-offset-2 hover:text-foreground"
            >
                <FormattedMessage id="nav.source_code" />
            </a>
        </footer>
    );
}
