// @vitest-environment jsdom
import { act, cleanup, renderHook } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { CounterOrderLine, CounterSavedOrder } from '../counter';
import { useOrderPickup } from './useOrderPickup';

const api = vi.hoisted(() => ({
  getCounterOrder: vi.fn(), handOverCounterPieces: vi.fn(), recordCounterPayment: vi.fn(), recordCounterSplitPayment: vi.fn(),
}));
vi.mock('../counter', () => api);

const line = (itemId: string, pieceCount: number, lineTotalMinor: number, handedOverCount = 0): CounterOrderLine => ({
  itemId, garmentId: 'shirt', serviceId: 'iron', garment: 'Shirt', service: 'Iron',
  quantity: pieceCount, unitPriceMinor: lineTotalMinor / pieceCount, lineTotalMinor, pieceCount, handedOverCount,
});
const order = (over: Partial<CounterSavedOrder> = {}): CounterSavedOrder => {
  const lines = over.lines ?? [line('iron', 3, 3000), line('dry', 2, 20000)];
  const pieces = lines.flatMap(({ itemId, pieceCount, handedOverCount }) =>
    Array.from({ length: pieceCount }, (_, index) => ({
      id: `${itemId}-${index + 1}`, itemId, shortId: '', garmentId: 'shirt', garment: 'Shirt', service: 'Iron',
      position: index + 1, total: pieceCount, matched: false, packingMatched: false,
      collectionMatched: index < handedOverCount, tagged: true,
    })),
  );
  return {
    orderId: 'o-1', orderNumber: 'SL-1', customerName: 'Rita', customerPhone: '9876543210',
    receivedAt: '2026-10-15T06:00:00Z', promisedAt: '2026-10-17T11:30:00Z', status: 'received',
    totalMinor: 23000, subtotalMinor: 23000, discountMinor: 0, manualDiscountMinor: 0,
    paidMinor: 0, balanceMinor: 23000, paymentStatus: 'unpaid', collectedAt: null,
    refundDueMinor: 0, payments: [], lines, pieces, printJobs: [], ...over,
  };
};

const setup = (current = order()) => {
  const onOrder = vi.fn();
  const onError = vi.fn();
  const onNotice = vi.fn();
  const hook = renderHook(({ value }: { value: CounterSavedOrder }) => useOrderPickup({ order: value, onOrder, onError, onNotice }), { initialProps: { value: current } });
  const { result } = hook;
  return {
    ...hook, onOrder, onError, onNotice,
    mode: (value: ReturnType<typeof useOrderPickup>['mode']) => act(() => result.current.setMode(value)),
    quantity: (id: string, count: number) => act(() => result.current.setQuantity(id, count)),
    method: (value: ReturnType<typeof useOrderPickup>['method']) => act(() => result.current.setMethod(value)),
    amount: (value: string) => act(() => result.current.setAmount(value)),
    cash: (value: string) => act(() => result.current.setSplitCash(value)),
    upi: (value: string) => act(() => result.current.setSplitUpi(value)),
    submit: () => act(() => result.current.submit()),
  };
};

beforeEach(() => {
  vi.resetAllMocks();
  vi.stubGlobal('localStorage', jsdom.window.localStorage);
  localStorage.clear();
  let n = 0;
  vi.spyOn(crypto, 'randomUUID').mockImplementation(() => `key-${++n}` as ReturnType<typeof crypto.randomUUID>);
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe('pickup amounts', () => {
  it('suggests the balance for Collect all, then values individual quantities for Collect some', () => {
    const pickup = setup();
    expect(pickup.result.current).toMatchObject({ going: 5, left: 0, amount: '230.00', action: 'Receive ₹230.00 and hand over 5 pieces', problem: '' });
    pickup.mode('some');
    expect(pickup.result.current).toMatchObject({ going: 0, left: 5, amount: '' });
    expect(pickup.result.current.problem).toContain('Choose what the customer is collecting');
    pickup.amount('5');
    expect(pickup.result.current.problem).toContain('Choose what the customer is collecting');
    pickup.mode('some');
    pickup.quantity('iron', 1);
    expect(pickup.result.current).toMatchObject({ going: 1, left: 4, amount: '10.00', action: 'Receive ₹10.00 and hand over 1 piece', problem: '' });
    pickup.amount('2.50');
    pickup.quantity('iron', 2);
    expect(pickup.result.current).toMatchObject({ going: 2, left: 3, amount: '2.50' });
  });

  it('asks to clear the balance before allowing the final pieces', async () => {
    const pickup = setup();
    for (const [value, message] of [['230.001', 'Enter the amount as a number'], ['231', 'cannot be more'], ['229.99', 'Take the whole balance first']]) {
      pickup.amount(value);
      expect(pickup.result.current.problem).toContain(message);
      await pickup.submit();
    }
    expect(api.recordCounterPayment).not.toHaveBeenCalled();
    expect(api.handOverCounterPieces).not.toHaveBeenCalled();
  });

  it('takes a payment on its own and suggests the balance', async () => {
    api.recordCounterPayment.mockResolvedValue(order({ paidMinor: 5000, balanceMinor: 18000 }));
    const pickup = setup();
    pickup.mode('payment');
    expect(pickup.result.current).toMatchObject({ going: 0, left: 5, amount: '230.00' });
    pickup.amount('0');
    expect(pickup.result.current.problem).toBe('Enter an amount to receive.');
    pickup.amount('50');
    pickup.method('upi');
    await pickup.submit();
    expect(api.recordCounterPayment).toHaveBeenCalledWith('o-1', { amountMinor: 5000, method: 'upi', idempotencyKey: 'key-1' });
    expect(api.handOverCounterPieces).not.toHaveBeenCalled();
    expect(pickup.onNotice).toHaveBeenCalledWith('Received ₹50.00.');
    expect(localStorage.length).toBe(0);
  });

  it('offers no-payment pickup and restores the payment choice when changing modes', async () => {
    const after = order({ lines: [line('iron', 3, 3000, 1), line('dry', 2, 20000)] });
    api.handOverCounterPieces.mockResolvedValue(after);
    const pickup = setup();
    pickup.mode('some');
    pickup.quantity('iron', 1);
    pickup.method('none');
    expect(pickup.result.current.action).toBe('Hand over 1 piece');
    pickup.mode('all');
    expect(pickup.result.current.method).toBe('cash');
    pickup.mode('some');
    pickup.method('none');
    await pickup.submit();
    expect(api.recordCounterPayment).not.toHaveBeenCalled();
    expect(api.handOverCounterPieces).toHaveBeenCalledWith('o-1', ['iron-1']);
    expect(pickup.onOrder).toHaveBeenCalledWith(after);
    expect(pickup.onNotice).toHaveBeenCalledWith('1 piece handed over.');
    expect(pickup.result.current).toMatchObject({ mode: 'all', method: 'cash', pending: false });
  });

  it('does not carry forward pieces already collected when another pickup updates the order', async () => {
    const fresh = order({ paidMinor: 23000, balanceMinor: 0, lines: [line('iron', 3, 3000, 3), line('dry', 2, 20000, 1)] });
    api.handOverCounterPieces.mockResolvedValue({ ...fresh, status: 'collected' });
    const pickup = setup();
    pickup.rerender({ value: fresh });
    expect(pickup.result.current.action).toBe('Hand over 1 piece');
    await pickup.submit();
    expect(api.handOverCounterPieces).toHaveBeenCalledWith('o-1', ['dry-2']);
    expect(pickup.onNotice).toHaveBeenCalledWith('1 piece handed over. Order collected.');
  });

  it('rejects changed or inconsistent piece details before taking a payment', async () => {
    api.getCounterOrder.mockResolvedValue(null);
    const pickup = setup(order({ pieces: [] }));
    await pickup.submit();
    expect(pickup.onError).toHaveBeenCalledWith(expect.objectContaining({ message: expect.stringContaining('Reopen the bill') }));
    expect(pickup.onOrder).not.toHaveBeenCalled();
    expect(api.recordCounterPayment).not.toHaveBeenCalled();
  });
});

describe('Cash + UPI', () => {
  it('suggests the remainder in the second editable box and keeps a partial split', async () => {
    const largeOrder = order({ totalMinor: 50000, balanceMinor: 50000 });
    const paid = order({ totalMinor: 50000, paidMinor: 30000, balanceMinor: 20000 });
    api.recordCounterSplitPayment.mockResolvedValue(paid);
    const pickup = setup(largeOrder);
    pickup.mode('payment');
    pickup.method('split');
    expect(pickup.result.current).toMatchObject({ splitCash: '', splitUpi: '', splitTotalMinor: 0, splitRemainingMinor: 50000 });
    pickup.cash('200');
    expect(pickup.result.current).toMatchObject({ splitUpi: '300.00', splitTotalMinor: 50000, splitRemainingMinor: 0 });
    pickup.upi('100');
    pickup.cash('250');
    expect(pickup.result.current).toMatchObject({ splitUpi: '100', splitTotalMinor: 35000, splitRemainingMinor: 15000 });
    pickup.cash('200');
    await pickup.submit();
    expect(api.recordCounterSplitPayment).toHaveBeenCalledWith('o-1', { cashMinor: 20000, upiMinor: 10000, idempotencyKey: 'key-1' });
    expect(api.handOverCounterPieces).not.toHaveBeenCalled();
    expect(pickup.onNotice).toHaveBeenCalledWith('Received ₹300.00 (₹200.00 Cash + ₹100.00 UPI).');
  });

  it('rejects blank, zero, malformed and over-balance splits, and a short final payment', () => {
    const pickup = setup(order({ totalMinor: 50000, balanceMinor: 50000 }));
    pickup.method('split');
    for (const [cash, upi, message] of [
      ['', '', 'positive Cash amount'],
      ['100', '', 'positive Cash amount'],
      ['-1', '100', 'Enter the amount as a number'],
      ['100', 'abc', 'Enter the amount as a number'],
      ['600', '100', 'The combined amount cannot be more'],
      ['100', '100', 'Take the whole balance first'],
    ]) {
      pickup.cash(cash);
      pickup.upi(upi);
      expect(pickup.result.current.problem).toContain(message);
    }
  });
});

describe('safe retry', () => {
  it('keeps the original single payment key after a lost reply and reopening the paid bill', async () => {
    const paid = order({ paidMinor: 23000, balanceMinor: 0 });
    api.recordCounterPayment.mockRejectedValueOnce(new Error('response lost')).mockResolvedValueOnce(paid);
    api.getCounterOrder.mockResolvedValue(paid);
    api.handOverCounterPieces.mockResolvedValue({ ...paid, status: 'collected' });
    const first = setup();
    await first.submit();
    expect(first.onOrder).toHaveBeenCalledWith(paid);
    expect(first.result.current.action).toBe('Retry payment');
    first.unmount();

    const again = setup(paid);
    await again.submit();
    expect(api.recordCounterPayment.mock.calls[1]).toEqual(api.recordCounterPayment.mock.calls[0]);
    expect(api.handOverCounterPieces).toHaveBeenCalledOnce();
    expect(again.onNotice).toHaveBeenCalledWith('Received ₹230.00. 5 pieces handed over. Order collected.');
    expect(localStorage.length).toBe(0);
  });

  it('keeps the original split key after a lost reply', async () => {
    const paid = order({ paidMinor: 23000, balanceMinor: 0 });
    api.recordCounterSplitPayment.mockRejectedValueOnce('response lost').mockResolvedValueOnce(paid);
    api.getCounterOrder.mockRejectedValueOnce(new Error('refresh interrupted'));
    api.handOverCounterPieces.mockResolvedValue(paid);
    const pickup = setup();
    pickup.method('split');
    pickup.cash('100');
    await pickup.submit();
    expect(pickup.onError).toHaveBeenLastCalledWith(expect.objectContaining({ message: 'refresh interrupted' }));
    await pickup.submit();
    expect(api.recordCounterSplitPayment.mock.calls[1]).toEqual(api.recordCounterSplitPayment.mock.calls[0]);
    expect(api.handOverCounterPieces).toHaveBeenCalledOnce();
  });

  it.each(['cash', 'split'] as const)('does not record %s again after a paid pickup fails with an uncertain reply', async method => {
    const paid = order({ paidMinor: 1000, balanceMinor: 22000 });
    const after = order({ paidMinor: 1000, balanceMinor: 22000, lines: [line('iron', 3, 3000, 1), line('dry', 2, 20000)] });
    const record = method === 'split' ? api.recordCounterSplitPayment : api.recordCounterPayment;
    record.mockResolvedValueOnce(paid);
    api.handOverCounterPieces.mockRejectedValueOnce(new Error('pickup reply lost')).mockResolvedValueOnce(after);
    api.getCounterOrder.mockResolvedValueOnce(after);
    const first = setup();
    first.mode('some');
    first.quantity('iron', 1);
    first.method(method);
    if (method === 'split') first.cash('4');
    await first.submit();
    expect(first.result.current).toMatchObject({ action: 'Retry pickup', paymentRecorded: true, pending: true });
    first.unmount();

    const again = setup(after);
    await again.submit();
    expect(record).toHaveBeenCalledOnce();
    expect(api.handOverCounterPieces.mock.calls).toEqual([['o-1', ['iron-1']], ['o-1', ['iron-1']]]);
    expect(again.onOrder).toHaveBeenCalledWith(after);
    expect(localStorage.length).toBe(0);
  });

  it('lets the cashier correct a payment definitively refused against the latest balance', async () => {
    const latest = order({ balanceMinor: 500, paidMinor: 22500 });
    api.recordCounterPayment
      .mockRejectedValueOnce('Payment cannot exceed the outstanding balance.')
      .mockResolvedValueOnce(order({ paidMinor: 23000, balanceMinor: 0 }));
    api.getCounterOrder.mockResolvedValueOnce(latest);
    const pickup = setup();
    pickup.mode('payment');
    pickup.amount('10');
    await pickup.submit();
    expect(pickup.result.current.pending).toBe(false);
    pickup.rerender({ value: latest });
    pickup.amount('5');
    await pickup.submit();
    expect(api.recordCounterPayment).toHaveBeenLastCalledWith('o-1', { amountMinor: 500, method: 'cash', idempotencyKey: 'key-2' });
  });

  it('preserves recorded payment and asks for the shortfall after a concurrent change', async () => {
    const paid = order({ balanceMinor: 0, paidMinor: 23000 });
    const latest = order({ balanceMinor: 2000, paidMinor: 21000 });
    api.recordCounterPayment.mockResolvedValueOnce(paid);
    api.handOverCounterPieces.mockRejectedValueOnce('This order still has ₹20.00 to pay. Take the payment before the last items go.');
    api.getCounterOrder.mockResolvedValueOnce(latest);
    const pickup = setup();
    await pickup.submit();
    expect(pickup.onOrder).toHaveBeenLastCalledWith(latest);
    expect(pickup.result.current).toMatchObject({ pending: false, amount: '' });
    pickup.rerender({ value: latest });
    expect(pickup.result.current.problem).toContain('₹20.00 more');
    expect(api.recordCounterPayment).toHaveBeenCalledOnce();
  });

  it('guards against a second click while the request runs', async () => {
    let finish: (value: CounterSavedOrder) => void = () => undefined;
    api.recordCounterPayment.mockReturnValueOnce(new Promise(resolve => { finish = resolve; }));
    api.handOverCounterPieces.mockResolvedValueOnce(order());
    const pickup = setup();
    let first: Promise<void> = Promise.resolve();
    act(() => { first = pickup.result.current.submit(); });
    expect(pickup.result.current.busy).toBe(true);
    await pickup.submit();
    expect(api.recordCounterPayment).toHaveBeenCalledOnce();
    await act(async () => { finish(order()); await first; });
    expect(pickup.result.current.busy).toBe(false);
  });

  it.each(['broken', '{}', '{"pieceIds":[],"paymentRecorded":false}'])('blocks unreadable recovery state %s', async stored => {
    localStorage.setItem('counter-order-action:o-1', stored);
    const corrupt = setup();
    expect(corrupt.result.current.problem).toContain('could not be read');
    await corrupt.submit();
    expect(api.recordCounterPayment).not.toHaveBeenCalled();
  });

  it('refuses to send a payment without saving its key first', async () => {
    vi.spyOn(Storage.prototype, 'setItem').mockImplementationOnce(() => { throw new Error('storage full'); });
    const pickup = setup();
    await pickup.submit();
    expect(pickup.onError).toHaveBeenCalledWith(expect.objectContaining({ message: 'storage full' }));
    expect(api.recordCounterPayment).not.toHaveBeenCalled();
  });

  it('retries a definitively refused request if local storage cannot clear it', async () => {
    api.recordCounterPayment.mockRejectedValueOnce('Order not found.');
    vi.spyOn(Storage.prototype, 'removeItem').mockImplementationOnce(() => { throw new Error('storage unavailable'); });
    const pickup = setup();
    await pickup.submit();
    expect(pickup.result.current.pending).toBe(true);
    expect(pickup.onError).toHaveBeenLastCalledWith(expect.objectContaining({ message: 'storage unavailable' }));
  });
});
