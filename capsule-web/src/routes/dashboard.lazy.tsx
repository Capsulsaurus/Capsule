import { createLazyFileRoute, Link } from '@tanstack/react-router';
import { Album, Image } from 'lucide-react';
import { FormattedMessage, useIntl } from 'react-intl';
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card';
import { useAlbums, useAssets } from '@/data/hooks';

export const Route = createLazyFileRoute('/dashboard')({
    component: () => <Dashboard />,
});

const Dashboard = () => {
    const intl = useIntl();
    const { data: assets = [] } = useAssets();
    const { data: albums = [] } = useAlbums();

    return (
        <div className="flex flex-col w-full min-h-screen bg-background">
            <main className="flex flex-col gap-8 p-4 md:p-10">
                <div className="flex items-center justify-between gap-4">
                    <h1 className="text-3xl font-bold">
                        <FormattedMessage id="dashboard.title" />
                    </h1>
                </div>
                <div className="grid gap-4 md:grid-cols-2 lg:grid-cols-4">
                    <Link to="/photos">
                        <Card className="transition-colors hover:bg-muted/50">
                            <CardHeader className="flex flex-row items-center justify-between pb-2">
                                <CardTitle className="text-sm font-medium">
                                    <FormattedMessage id="nav.photos" />
                                </CardTitle>
                                <Image className="w-4 h-4 text-muted-foreground" />
                            </CardHeader>
                            <CardContent>
                                <div className="text-2xl font-bold">
                                    {intl.formatNumber(assets.length)}
                                </div>
                            </CardContent>
                        </Card>
                    </Link>

                    <Link to="/albums">
                        <Card className="transition-colors hover:bg-muted/50">
                            <CardHeader className="flex flex-row items-center justify-between pb-2">
                                <CardTitle className="text-sm font-medium">
                                    <FormattedMessage id="nav.albums" />
                                </CardTitle>
                                <Album className="w-4 h-4 text-muted-foreground" />
                            </CardHeader>
                            <CardContent>
                                <div className="text-2xl font-bold">
                                    {intl.formatNumber(albums.length)}
                                </div>
                            </CardContent>
                        </Card>
                    </Link>
                </div>
            </main>
        </div>
    );
};
