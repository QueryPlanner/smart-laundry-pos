// @vitest-environment jsdom
import React from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import type { CounterOrderLine, CounterSavedOrder } from '@/lib/localFirst/counter';
import { OrderPage, type OrderPageProps } from './OrderPage';

const api = vi.hoisted(() => ({ getCounterOrder: vi.fn(), handOverCounterItems: vi.fn(), recordCounterPayment: vi.fn(), recordCounterSplitPayment: vi.fn(), quoteCounterOrder: vi.fn(), editCounterOrder: vi.fn(), voidCounterPayment: vi.fn() }));
vi.mock('@/lib/localFirst/counter', () => api);

const line = (itemId: string, garment: string, service: string, pieceCount: number, lineTotalMinor: number, handedOverCount = 0): CounterOrderLine => ({
  itemId, garmentId: itemId, serviceId: 'svc', garment, service, quantity: pieceCount, unitPriceMinor: lineTotalMinor / Math.max(1, pieceCount), lineTotalMinor, pieceCount, handedOverCount,
});
const order = (over: Partial<CounterSavedOrder> = {}): CounterSavedOrder => ({
  orderId: 'o-1', orderNumber: '202610170001', customerName: 'Rita Mehta', customerPhone: '9876543210', receivedAt: '2026-10-15T06:00:00Z', promisedAt: '2026-10-17T11:30:00Z',
  status: 'received', totalMinor: 23000, paidMinor: 0, balanceMinor: 23000, paymentStatus: 'unpaid', collectedAt: null, refundDueMinor: 0, payments: [],
  lines: [line('iron', 'Shirt', 'Iron', 3, 3000), line('dry', 'Saree', 'Dry Clean', 2, 20000)],
  pieces: [{ id: 'p-1', itemId: 'i-1', shortId: '2610170001-1', garmentId: 'saree', garment: 'Saree', service: 'Dry Clean', position: 1, total: 2, matched: false, packingMatched: false, collectionMatched: false, tagged: true }],
  printJobs: [], ...over,
});
const props = (over: Partial<OrderPageProps> = {}): OrderPageProps => ({
  order: order(), isAdmin: true, busy: false, backLabel: 'Orders', onBack: vi.fn(), onOrder: vi.fn(), onError: vi.fn(), onNotice: vi.fn(), onCustomer: vi.fn(),
  onPreviewBill: vi.fn(), onReprintBill: vi.fn(), onReprintTags: vi.fn(), onOpenPrints: vi.fn(), onTrash: vi.fn(), onRequestTrash: vi.fn(), ...over,
});
const button = (name: string | RegExp) => screen.getByRole('button', { name }) as HTMLButtonElement;
const items = () => within(screen.getByRole('list', { name: 'Items' }));

beforeEach(() => { vi.clearAllMocks(); });
afterEach(cleanup);

const editableCatalogue = { garments: [], services: [], rates: [] };

describe('OrderPage edit bill', () => {
  it('offers Edit bill to an admin who has the rate card, and returns to the bill from it', () => {
    api.quoteCounterOrder.mockReturnValue(new Promise(() => undefined));
    render(<OrderPage {...props({ catalogue: editableCatalogue })} />);
    fireEvent.click(button('Edit bill'));
    expect(screen.getByRole('region', { name: 'Edit bill' })).toBeTruthy();
    fireEvent.click(button('← Back to bill'));
    expect(screen.getByRole('region', { name: 'Order detail' })).toBeTruthy();
  });

  it('shows the saved bill again after a save and passes the new order on', async () => {
    api.quoteCounterOrder.mockResolvedValue({ lines: [], subtotalMinor: 23000, discountPercentBp: 0, discountMinor: 0, manualDiscountMinor: 0, totalMinor: 23000, pieceCount: 5, promisedAt: '', catalogueVersion: '2' });
    const updated = order({ customerName: 'Rita M' });
    api.editCounterOrder.mockResolvedValue(updated);
    const p = props({ catalogue: editableCatalogue, order: order({ lines: [line('iron', 'Shirt', 'Iron', 3, 3000)] }) });
    render(<OrderPage {...p} />);
    fireEvent.click(button('Edit bill'));
    fireEvent.change(screen.getByLabelText('Reason for the change'), { target: { value: 'Fix the name' } });
    await waitFor(() => expect(button('Save changes').disabled).toBe(false));
    fireEvent.click(button('Save changes'));
    await waitFor(() => expect(p.onOrder).toHaveBeenCalledWith(updated));
    expect(screen.getByRole('region', { name: 'Order detail' })).toBeTruthy();
  });

  it('never offers Edit bill to staff, without the rate card, or on a cancelled order', () => {
    const { rerender } = render(<OrderPage {...props({ catalogue: editableCatalogue, isAdmin: false })} />);
    expect(screen.queryByRole('button', { name: 'Edit bill' })).toBeNull();
    rerender(<OrderPage {...props({ catalogue: null })} />);
    expect(screen.queryByRole('button', { name: 'Edit bill' })).toBeNull();
    rerender(<OrderPage {...props({ catalogue: editableCatalogue, order: order({ status: 'cancelled' }) })} />);
    expect(screen.queryByRole('button', { name: 'Edit bill' })).toBeNull();
  });

  it('falls back to the bill if the rate card goes away while editing', () => {
    api.quoteCounterOrder.mockReturnValue(new Promise(() => undefined));
    const p = props({ catalogue: editableCatalogue });
    const { rerender } = render(<OrderPage {...p} />);
    fireEvent.click(button('Edit bill'));
    rerender(<OrderPage {...p} catalogue={null} />);
    expect(screen.getByRole('region', { name: 'Order detail' })).toBeTruthy();
  });
});

describe('OrderPage', () => {
  it('shows the bill, the customer, the lines with their amounts and the money', () => {
    render(<OrderPage {...props()} />);
    expect(screen.getByRole('heading', { name: '202610170001' })).toBeTruthy();
    expect(screen.getByText('Not collected')).toBeTruthy();
    expect(items().getByText('3 × Shirt · Iron')).toBeTruthy();
    expect(items().getByText('₹30.00')).toBeTruthy();
    expect(items().getAllByText('At the shop')).toHaveLength(2);
    const money = within(screen.getByRole('region', { name: 'Payment' }));
    expect(money.getByText('Balance').nextSibling?.textContent).toBe('₹230.00');
    expect(screen.queryByRole('list', { name: 'Payment history' })).toBeNull();
    expect(button('Receive ₹230.00 and hand over 5 pieces').disabled).toBe(false);
  });

  it('opens the customer’s bills from the name, and runs the bill and trash actions', () => {
    const p = props();
    render(<OrderPage {...p} />);
    fireEvent.click(button('Rita Mehta'));
    fireEvent.click(button('← Orders'));
    fireEvent.click(button('Preview bill'));
    fireEvent.click(button('Reprint bill'));
    fireEvent.click(button('Reprint tags'));
    fireEvent.click(button('Print status'));
    fireEvent.click(button('Move to trash'));
    fireEvent.click(button('Confirm move to trash'));
    expect(p.onCustomer).toHaveBeenCalledWith('9876543210');
    for (const callback of [p.onBack, p.onPreviewBill, p.onReprintBill, p.onReprintTags, p.onOpenPrints, p.onTrash]) expect(callback).toHaveBeenCalledOnce();
  });

  it('offers no tag reprint when nothing was tagged', () => {
    render(<OrderPage {...props({ order: order({ pieces: [] }) })} />);
    expect(screen.queryByRole('button', { name: 'Reprint tags' })).toBeNull();
  });

  it('hands over the ticked lines with the share they cost, as the cashier chooses', async () => {
    const after = order({ paidMinor: 3000, balanceMinor: 20000, lines: [line('iron', 'Shirt', 'Iron', 3, 3000, 3), line('dry', 'Saree', 'Dry Clean', 2, 20000)] });
    api.recordCounterPayment.mockResolvedValue(order({ paidMinor: 3000, balanceMinor: 20000 }));
    api.handOverCounterItems.mockResolvedValue(after);
    const p = props();
    render(<OrderPage {...p} />);
    fireEvent.click(screen.getByRole('checkbox', { name: 'Hand over 2 × Saree · Dry Clean' }));
    expect((screen.getByLabelText('Amount received now (₹)') as HTMLInputElement).value).toBe('30.00');
    fireEvent.click(button('UPI'));
    expect(button('UPI').getAttribute('aria-pressed')).toBe('true');
    fireEvent.click(button('Receive ₹30.00 and hand over 3 pieces'));
    await waitFor(() => expect(p.onNotice).toHaveBeenCalledWith('Received ₹30.00. 3 pieces handed over.'));
    expect(api.recordCounterPayment).toHaveBeenCalledWith('o-1', expect.objectContaining({ amountMinor: 3000, method: 'upi' }));
    expect(p.onOrder).toHaveBeenLastCalledWith(after);
  });

  it('says why the button cannot be used, and lets the amount be typed', () => {
    render(<OrderPage {...props()} />);
    fireEvent.change(screen.getByLabelText('Amount received now (₹)'), { target: { value: '100' } });
    expect(screen.getByRole('alert').textContent).toContain('take the whole balance first');
    expect(button('Receive ₹100.00 and hand over 5 pieces').disabled).toBe(true);
  });

  it('shows what is already taken and the payments so far, for a part collected order', () => {
    const part = order({
      paidMinor: 3000, balanceMinor: 20000,
      lines: [line('iron', 'Shirt', 'Iron', 3, 3000, 3), line('dry', 'Saree', 'Dry Clean', 2, 20000, 1)],
      payments: [{ id: 'pay-1', at: '2026-10-16T06:00:00Z', method: 'upi', amountMinor: 3000, reference: null, kind: 'settlement', voided: false },
        { id: 'pay-2', at: '2026-10-16T07:00:00Z', method: 'cash', amountMinor: 500, reference: null, kind: 'settlement', voided: true }],
    });
    render(<OrderPage {...props({ order: part })} />);
    expect(screen.getByText('Part collected')).toBeTruthy();
    expect(items().getByText('Taken')).toBeTruthy();
    expect(items().getByText('1 of 2 taken')).toBeTruthy();
    expect(items().queryByRole('checkbox', { name: /Shirt/ })).toBeNull();
    const history = within(screen.getByRole('list', { name: 'Payment history' }));
    expect(history.getByText('UPI')).toBeTruthy();
    expect(history.getByText('Cancelled')).toBeTruthy();
  });

  it('shows a collected order with its date and no pickup box', () => {
    const done = order({ status: 'collected', collectedAt: '2026-10-18T06:00:00Z', paidMinor: 23000, balanceMinor: 0, lines: [line('iron', 'Shirt', 'Iron', 3, 3000, 3), line('old', 'Coat', 'Wash', 0, 0)] });
    render(<OrderPage {...props({ order: done })} />);
    expect(screen.getAllByText('Collected')).toHaveLength(1);
    expect(screen.getByText(/^Collected 18 Oct 2026/)).toBeTruthy();
    expect(screen.queryByLabelText('Amount received now (₹)')).toBeNull();
    expect(screen.queryAllByRole('checkbox')).toHaveLength(0);
  });

  it('shows a cancelled order as cancelled, with nothing to pay or hand over', () => {
    render(<OrderPage {...props({ order: order({ status: 'cancelled', balanceMinor: -500 }) })} />);
    expect(screen.getByRole('status').textContent).toContain('cancelled');
    expect(within(screen.getByRole('region', { name: 'Payment' })).getByText('Balance').nextSibling?.textContent).toBe('₹0.00');
    expect(screen.queryByLabelText('Amount received now (₹)')).toBeNull();
  });

  it('locks every action while the shell is busy', () => {
    render(<OrderPage {...props({ busy: true })} />);
    for (const name of ['Preview bill', 'Reprint bill', 'Reprint tags', 'Print status', 'Move to trash']) expect(button(name).disabled).toBe(true);
    expect((screen.getByLabelText('Amount received now (₹)') as HTMLInputElement).disabled).toBe(true);
    expect(button(/Receive/).disabled).toBe(true);
  });

  it('says it is saving while the pickup is being recorded', async () => {
    let finish: (value: CounterSavedOrder) => void = () => undefined;
    api.handOverCounterItems.mockReturnValue(new Promise(resolve => { finish = resolve; }));
    render(<OrderPage {...props({ order: order({ paidMinor: 23000, balanceMinor: 0 }) })} />);
    fireEvent.click(button('Hand over 5 pieces'));
    expect(await screen.findByRole('button', { name: 'Saving…' })).toBeTruthy();
    finish(order({ status: 'collected', paidMinor: 23000, balanceMinor: 0 }));
    await waitFor(() => expect(screen.queryByRole('button', { name: 'Saving…' })).toBeNull());
  });
});

describe('OrderPage Cash + UPI split', () => {
  it('offers two amount boxes with the combined amount and the balance left', async () => {
    const open = order({ totalMinor: 50000, balanceMinor: 50000 });
    const paid = order({ totalMinor: 50000, paidMinor: 50000, balanceMinor: 0 });
    const after = order({ totalMinor: 50000, status: 'collected', paidMinor: 50000, balanceMinor: 0, lines: [line('iron', 'Shirt', 'Iron', 3, 3000, 3), line('dry', 'Saree', 'Dry Clean', 2, 20000, 2)] });
    api.recordCounterSplitPayment.mockResolvedValue(paid);
    api.handOverCounterItems.mockResolvedValue(after);
    const p = props({ order: open });
    render(<OrderPage {...p} />);
    fireEvent.click(button('Cash + UPI'));
    expect(button('Cash + UPI').getAttribute('aria-pressed')).toBe('true');
    expect(screen.queryByLabelText('Amount received now (₹)')).toBeNull();
    const cash = screen.getByLabelText('Cash amount (₹)') as HTMLInputElement;
    const upi = screen.getByLabelText('UPI amount (₹)') as HTMLInputElement;
    expect(cash.value).toBe('');
    expect(upi.value).toBe('');
    fireEvent.change(cash, { target: { value: '200' } });
    fireEvent.change(upi, { target: { value: '300' } });
    const payment = within(screen.getByRole('region', { name: 'Payment' }));
    expect(payment.getByText('Combined').nextSibling?.textContent).toBe('₹500.00');
    expect(payment.getByText('Balance after').nextSibling?.textContent).toBe('₹0.00');
    fireEvent.click(button('Receive ₹200.00 Cash + ₹300.00 UPI and hand over 5 pieces'));
    await waitFor(() => expect(p.onNotice).toHaveBeenCalledWith('Received ₹500.00 (₹200.00 Cash + ₹300.00 UPI). 5 pieces handed over. Order collected.'));
    expect(api.recordCounterSplitPayment).toHaveBeenCalledWith('o-1', expect.objectContaining({ cashMinor: 20000, upiMinor: 30000 }));
    expect(p.onOrder).toHaveBeenLastCalledWith(after);
  });

  it('shows why a split cannot be used and keeps the last-items rule', () => {
    render(<OrderPage {...props({ order: order({ totalMinor: 50000, balanceMinor: 50000 }) })} />);
    fireEvent.click(button('Cash + UPI'));
    expect(screen.getByRole('alert').textContent).toBe('Enter a positive Cash amount and a positive UPI amount.');
    fireEvent.change(screen.getByLabelText('Cash amount (₹)'), { target: { value: '100' } });
    fireEvent.change(screen.getByLabelText('UPI amount (₹)'), { target: { value: '100' } });
    expect(screen.getByRole('alert').textContent).toContain('take the whole balance first');
    expect(button('Receive ₹100.00 Cash + ₹100.00 UPI and hand over 5 pieces').disabled).toBe(true);
  });
});
