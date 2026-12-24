import { FormattedMessage, useIntl } from 'react-intl';
import { Button } from '@/components/ui/button';
import {
    Dialog,
    DialogContent,
    DialogDescription,
    DialogFooter,
    DialogHeader,
    DialogTitle,
} from '@/components/ui/dialog';
import { type DataCost, readableSize } from '@/lib/connection';

/** What is about to be sent, and what the connection costs. */
export interface SpendRequest {
    cost: DataCost;
    count: number;
    bytes: number;
}

/** The question asked before an upload on a connection that costs something. */
export function SpendDataDialog({
    request,
    onAnswer,
}: {
    request: SpendRequest | null;
    onAnswer: (send: boolean) => void;
}) {
    return (
        <Dialog
            open={request !== null}
            onOpenChange={(open) => !open && onAnswer(false)}
        >
            <DialogContent>
                {request && (
                    <SpendDataQuestion request={request} onAnswer={onAnswer} />
                )}
            </DialogContent>
        </Dialog>
    );
}

function SpendDataQuestion({
    request,
    onAnswer,
}: {
    request: SpendRequest;
    onAnswer: (send: boolean) => void;
}) {
    return (
        <>
            <DialogHeader>
                <DialogTitle>
                    <SpendDataTitle cost={request.cost} />
                </DialogTitle>
                <DialogDescription>
                    <SpendDataBody request={request} />
                </DialogDescription>
            </DialogHeader>
            <DialogFooter>
                <Button variant="outline" onClick={() => onAnswer(false)}>
                    <FormattedMessage id="network.ask.not_now" />
                </Button>
                <Button onClick={() => onAnswer(true)}>
                    <FormattedMessage id="network.ask.upload" />
                </Button>
            </DialogFooter>
        </>
    );
}

/** Why the question is asked. */
export function SpendDataTitle({ cost }: { cost: DataCost }) {
    return cost === 'data-saver' ? (
        <FormattedMessage id="network.ask.title_data_saver" />
    ) : (
        <FormattedMessage id="network.ask.title_metered" />
    );
}

/** What would be sent. */
export function SpendDataBody({ request }: { request: SpendRequest }) {
    const intl = useIntl();
    const { value, unit } = readableSize(request.bytes);
    return (
        <FormattedMessage
            id="network.ask.upload_body"
            values={{
                count: request.count,
                size: intl.formatNumber(value, { style: 'unit', unit }),
            }}
        />
    );
}
