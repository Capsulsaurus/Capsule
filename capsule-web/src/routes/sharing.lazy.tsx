import { createLazyFileRoute } from '@tanstack/react-router';
import { Share2 } from 'lucide-react';
import { FormattedMessage } from 'react-intl';

export const Route = createLazyFileRoute('/sharing')({
    component: Sharing,
});

function Sharing() {
    return (
        <div className="flex flex-col items-center justify-center p-20 text-center min-h-[50vh]">
            <div className="bg-muted/50 p-6 rounded-full mb-6">
                <Share2 className="w-12 h-12 text-muted-foreground" />
            </div>
            <h1 className="text-2xl font-bold mb-2">
                <FormattedMessage id="nav.sharing" />
            </h1>
            <p className="text-muted-foreground max-w-md">
                <FormattedMessage id="sharing.description" />
            </p>
        </div>
    );
}
