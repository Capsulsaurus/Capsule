// Guest drop uploader: `https://server.tld/u/{opaque-id}#{drop_pubkey}`.
//
// No auth, no account. The `#{drop_pubkey}` fragment (the link's Drop Key, plus any passphrase
// salt/params) stays in the browser — it is never sent to the server. Each selected file is sealed
// entirely client-side via the `capsule-wasm` module (fresh key `K`, STREAM-encrypted, `K`
// encapsulated to the Drop Key) and streamed to the drop endpoints. This surface is strictly
// contribute-only: it can add files to the owner's staging inbox and nothing more — it never lists
// or reads anything back but its own drop's status (SSoT: the Web Upload design doc —
// Contribute-only). A file is shown uploaded only once the server's deposit has filed it, and
// failed with the deposit's reason once it was refused. A not-found / revoked / expired link is
// one indistinguishable server `404`, surfaced as a single generic message.

import { createFileRoute } from '@tanstack/react-router';
import {
    CheckCircle2Icon,
    LockIcon,
    ShieldCheckIcon,
    UploadIcon,
} from 'lucide-react';
import type React from 'react';
import { useCallback, useMemo, useRef, useState } from 'react';
import { FormattedMessage, useIntl } from 'react-intl';
import { SpendDataDialog } from '@/components/spend-data-dialog';
import { Button } from '@/components/ui/button';
import {
    Card,
    CardContent,
    CardDescription,
    CardHeader,
    CardTitle,
} from '@/components/ui/card';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { type SpendRequest, spendRequest } from '@/lib/connection';
import { parseDropFragment } from '@/lib/drop-fragment';
import { PassphraseProver, sealAsset } from '@/lib/drop-seal';
import {
    type DropFailureCode,
    DropUploadError,
    uploadDrop,
} from '@/lib/drop-upload';
import { initWasm, openApi } from '@/lib/wasm';

export const Route = createFileRoute('/u/$opaqueId')({
    component: DropUploader,
});

/** Base origin for the drop serve endpoints. Empty (same-origin) in production — the home server
 *  serves both this uploader and `/u/…`; overridable for split dev deployments. */
const DROP_BASE = import.meta.env.PUBLIC_SHARE_URL ?? '';

/** The i18n catalog key for each upload failure class. */
const FAILURE_KEY: Record<DropFailureCode, string> = {
    unavailable: 'drop.error.unavailable',
    rate_limited: 'drop.error.rate_limited',
    too_large: 'drop.error.too_large',
    quota: 'drop.error.quota',
    cap: 'drop.error.cap',
    passphrase: 'drop.error.passphrase',
    unsupported_type: 'drop.error.unsupported_type',
    generic: 'drop.error.generic',
};

/** Per-file upload lifecycle. */
type FileStatus =
    | { kind: 'pending' }
    | { kind: 'sealing' }
    | { kind: 'uploading'; percent: number }
    | { kind: 'done' }
    | { kind: 'failed'; code: DropFailureCode };

interface SelectedFile {
    /** A stable per-selection id (the file list is never reordered; used as the React key). */
    id: string;
    file: File;
    status: FileStatus;
}

function DropUploader() {
    const { opaqueId } = Route.useParams();

    // The fragment carries the Drop Key (+ passphrase params) and is never sent to the server.
    const link = useMemo(
        () => parseDropFragment(window.location.hash.replace(/^#/, '')),
        [],
    );

    if (!link) {
        return (
            <Shell>
                <Notice
                    titleId="drop.incomplete.title"
                    bodyId="drop.incomplete.body"
                />
            </Shell>
        );
    }
    return <DropForm opaqueId={opaqueId} link={link} />;
}

function DropForm({
    opaqueId,
    link,
}: {
    opaqueId: string;
    link: NonNullable<ReturnType<typeof parseDropFragment>>;
}) {
    const [files, setFiles] = useState<SelectedFile[]>([]);
    const [passphrase, setPassphrase] = useState('');
    const [passphraseWrong, setPassphraseWrong] = useState(false);
    const [busy, setBusy] = useState(false);
    const [asking, setAsking] = useState<{
        request: SpendRequest;
        /** The one file to try again, or every one not sent yet. */
        only?: string;
    } | null>(null);
    const inputRef = useRef<HTMLInputElement>(null);
    // Kept between files and retries: deriving is slow, and it learns the server's clock.
    const proverRef = useRef<{
        passphrase: string;
        prover: PassphraseProver;
    } | null>(null);

    const protectedLink = link.passphrase !== null;
    const allDone =
        files.length > 0 && files.every((f) => f.status.kind === 'done');
    const doneCount = files.filter((f) => f.status.kind === 'done').length;

    const setStatus = useCallback((index: number, status: FileStatus) => {
        setFiles((prev) =>
            prev.map((f, i) => (i === index ? { ...f, status } : f)),
        );
    }, []);

    const onPick = (e: React.ChangeEvent<HTMLInputElement>) => {
        const picked = Array.from(e.target.files ?? []);
        setFiles(
            picked.map((file, i) => ({
                id: `${Date.now()}-${i}-${file.name}`,
                file,
                status: { kind: 'pending' },
            })),
        );
        // Allow re-picking the same file(s) to reset the flow.
        if (inputRef.current) inputRef.current.value = '';
    };

    /** What proves the typed passphrase, derived once per passphrase; it never leaves. */
    const proverFor = useCallback(
        async (typed: string): Promise<PassphraseProver | null> => {
            await initWasm();
            if (!link.passphrase) return null;
            if (proverRef.current?.passphrase !== typed) {
                proverRef.current = {
                    passphrase: typed,
                    prover: new PassphraseProver(
                        opaqueId,
                        typed,
                        link.passphrase,
                    ),
                };
            }
            return proverRef.current.prover;
        },
        [link.passphrase, opaqueId],
    );

    /** Seal + upload one file, threading its lifecycle into per-file state. */
    const uploadOne = useCallback(
        async (index: number, file: File): Promise<'ok' | DropFailureCode> => {
            try {
                setStatus(index, { kind: 'sealing' });
                const prover = await proverFor(passphrase);
                const bytes = new Uint8Array(await file.arrayBuffer());
                const contentType = file.type || 'application/octet-stream';
                const sealed = sealAsset(
                    bytes,
                    link.dropPubkey,
                    opaqueId,
                    contentType,
                    file.name || null,
                );
                setStatus(index, { kind: 'uploading', percent: 0 });
                await uploadDrop({
                    api: await openApi(DROP_BASE),
                    opaqueId,
                    sealed,
                    prover,
                    onProgress: (fraction) =>
                        setStatus(index, {
                            kind: 'uploading',
                            percent: Math.round(fraction * 100),
                        }),
                });
                setStatus(index, { kind: 'done' });
                return 'ok';
            } catch (err) {
                const code =
                    err instanceof DropUploadError ? err.code : 'generic';
                setStatus(index, { kind: 'failed', code });
                return code;
            }
        },
        [link.dropPubkey, opaqueId, passphrase, proverFor, setStatus],
    );

    /** The files not sent yet, or the one of them that `only` names. */
    const waiting = (only?: string) =>
        files
            .map((f, i) => ({ f, i }))
            .filter(
                ({ f }) =>
                    f.status.kind !== 'done' &&
                    (only === undefined || f.id === only),
            );

    /** Upload what is {@link waiting}, one after the other. */
    const upload = async (only?: string) => {
        if (busy || (protectedLink && !passphrase)) return;
        setBusy(true);
        setPassphraseWrong(false);

        for (const { f, i } of waiting(only)) {
            // Sequential by design: one drop at a time keeps memory bounded and the owner's
            // per-link caps + quota checks strictly ordered.
            const outcome = await uploadOne(i, f.file);
            if (outcome === 'passphrase') {
                // A rejected proof: prompt again and stop (the rest would fail identically).
                setPassphraseWrong(true);
                break;
            }
        }
        setBusy(false);
    };

    /** Upload at once, or ask first on a connection that costs something. */
    const startUpload = (only?: string) => {
        const request = spendRequest(waiting(only).map(({ f }) => f.file.size));
        if (request) {
            setAsking({ request, only });
        } else {
            void upload(only);
        }
    };

    if (allDone) {
        return (
            <Shell>
                <Card className="mx-auto w-full max-w-md">
                    <CardHeader>
                        <CardTitle className="flex items-center gap-2">
                            <CheckCircle2Icon className="h-5 w-5 text-green-600" />
                            <FormattedMessage id="drop.done.title" />
                        </CardTitle>
                        <CardDescription>
                            <FormattedMessage id="drop.done.body" />
                        </CardDescription>
                    </CardHeader>
                </Card>
            </Shell>
        );
    }

    return (
        <Shell>
            <Card className="mx-auto w-full max-w-xl">
                <CardHeader>
                    <div className="flex items-center justify-between gap-2">
                        <CardTitle>
                            <FormattedMessage id="drop.title" />
                        </CardTitle>
                        <span className="inline-flex items-center gap-1 rounded-full bg-muted px-3 py-1 text-xs text-muted-foreground">
                            <UploadIcon className="h-3.5 w-3.5" />
                            <FormattedMessage id="drop.upload_only_badge" />
                        </span>
                    </div>
                    <CardDescription>
                        <FormattedMessage id="drop.subtitle" />
                    </CardDescription>
                </CardHeader>
                <CardContent className="grid gap-4">
                    {protectedLink && (
                        <div className="grid gap-2">
                            <Label
                                htmlFor="drop-passphrase"
                                className="flex items-center gap-2"
                            >
                                <LockIcon className="h-4 w-4" />
                                <FormattedMessage id="drop.passphrase.label" />
                            </Label>
                            <Input
                                id="drop-passphrase"
                                type="password"
                                autoComplete="off"
                                value={passphrase}
                                disabled={busy}
                                onChange={(e) => setPassphrase(e.target.value)}
                            />
                            {passphraseWrong && (
                                <p className="text-sm text-destructive">
                                    <FormattedMessage id="drop.passphrase.wrong" />
                                </p>
                            )}
                        </div>
                    )}

                    <div className="grid gap-2">
                        <Label htmlFor="drop-files">
                            <FormattedMessage id="drop.picker.label" />
                        </Label>
                        <input
                            ref={inputRef}
                            id="drop-files"
                            type="file"
                            multiple
                            className="hidden"
                            onChange={onPick}
                        />
                        <Button
                            type="button"
                            variant="outline"
                            disabled={busy}
                            onClick={() => inputRef.current?.click()}
                        >
                            <FormattedMessage id="drop.picker.button" />
                        </Button>
                    </div>

                    {files.length === 0 ? (
                        <p className="text-sm text-muted-foreground">
                            <FormattedMessage id="drop.picker.empty" />
                        </p>
                    ) : (
                        <ul className="grid gap-2">
                            {files.map((f) => (
                                <FileRow
                                    key={f.id}
                                    file={f}
                                    onRetry={() => startUpload(f.id)}
                                />
                            ))}
                        </ul>
                    )}

                    {files.length > 0 && (
                        <div className="flex items-center justify-between gap-3">
                            <span className="text-sm text-muted-foreground">
                                <FormattedMessage
                                    id="drop.summary"
                                    values={{
                                        done: doneCount,
                                        total: files.length,
                                    }}
                                />
                            </span>
                            <Button
                                type="button"
                                disabled={
                                    busy ||
                                    (protectedLink && !passphrase) ||
                                    allDone
                                }
                                onClick={() => startUpload()}
                            >
                                {busy ? (
                                    <FormattedMessage id="drop.upload.busy" />
                                ) : (
                                    <FormattedMessage
                                        id="drop.upload.button"
                                        values={{ count: files.length }}
                                    />
                                )}
                            </Button>
                        </div>
                    )}

                    <p className="flex items-start gap-2 rounded-md bg-muted/50 p-3 text-xs text-muted-foreground">
                        <ShieldCheckIcon className="mt-0.5 h-4 w-4 flex-shrink-0" />
                        <FormattedMessage id="drop.privacy_note" />
                    </p>
                </CardContent>
            </Card>
            <SpendDataDialog
                request={asking?.request ?? null}
                onAnswer={(send) => {
                    setAsking(null);
                    if (send) void upload(asking?.only);
                }}
            />
        </Shell>
    );
}

/** One file's row: name + a localized status (and a retry button when it failed). */
function FileRow({
    file,
    onRetry,
}: {
    file: SelectedFile;
    onRetry: () => void;
}) {
    const intl = useIntl();
    const { status } = file;
    let statusText: string;
    switch (status.kind) {
        case 'pending':
            statusText = intl.formatMessage({ id: 'drop.file.pending' });
            break;
        case 'sealing':
            statusText = intl.formatMessage({ id: 'drop.file.sealing' });
            break;
        case 'uploading':
            statusText = intl.formatMessage(
                { id: 'drop.file.uploading' },
                { percent: status.percent },
            );
            break;
        case 'done':
            statusText = intl.formatMessage({ id: 'drop.file.done' });
            break;
        case 'failed':
            statusText = intl.formatMessage({ id: FAILURE_KEY[status.code] });
            break;
    }

    return (
        <li className="flex items-center justify-between gap-3 rounded-md border p-2 text-sm">
            <span className="min-w-0 flex-1 truncate font-mono">
                {file.file.name}
            </span>
            <span
                className={
                    status.kind === 'failed'
                        ? 'text-destructive'
                        : status.kind === 'done'
                          ? 'text-green-600'
                          : 'text-muted-foreground'
                }
            >
                {statusText}
            </span>
            {status.kind === 'failed' && (
                <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    onClick={onRetry}
                >
                    <FormattedMessage id="drop.file.retry" />
                </Button>
            )}
        </li>
    );
}

/** Full-page, centered container for the unauthenticated guest surface. */
function Shell({ children }: { children: React.ReactNode }) {
    return (
        <div className="flex min-h-screen flex-col items-center justify-center bg-muted/40 p-4">
            <div className="w-full max-w-2xl">{children}</div>
        </div>
    );
}

/** A titled failure/notice card. */
function Notice({ titleId, bodyId }: { titleId: string; bodyId: string }) {
    return (
        <Card className="mx-auto w-full max-w-sm">
            <CardHeader>
                <CardTitle>
                    <FormattedMessage id={titleId} />
                </CardTitle>
                <CardDescription>
                    <FormattedMessage id={bodyId} />
                </CardDescription>
            </CardHeader>
        </Card>
    );
}
