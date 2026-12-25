import { expect, test } from 'bun:test';
import { renderToString } from 'react-dom/server';
import { IntlProvider } from 'react-intl';
import messages from '@/i18n/messages/en.json';
import { SpendDataBody, SpendDataTitle } from './spend-data-dialog';

function text(node: React.ReactNode): string {
    return renderToString(
        <IntlProvider locale="en" messages={messages as Record<string, string>}>
            {node}
        </IntlProvider>,
    );
}

test('the question names the reason, the count and the size', () => {
    const request = { cost: 'metered', count: 3, bytes: 41_600_000 } as const;
    expect(text(<SpendDataTitle cost="metered" />)).toContain('mobile data');
    expect(text(<SpendDataTitle cost="data-saver" />)).toContain('data saver');
    const body = text(<SpendDataBody request={request} />);
    expect(body).toContain('3 files');
    expect(body).toContain('42 MB');
});
