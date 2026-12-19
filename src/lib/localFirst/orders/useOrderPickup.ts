import { useRef, useState } from 'react';
import { getCounterOrder, handOverCounterPieces, recordCounterPayment, recordCounterSplitPayment } from '../counter';
import type { CounterPaymentMethod, CounterRecordPaymentInput, CounterRecordSplitPaymentInput, CounterSavedOrder } from '../counter';
import { parsePaymentAmountMinor, rupeesText } from '../payment';
import { allQuantities, finishesOrder, piecesGoing, remaining, rupees, selectedPieceIds, suggestedPaymentMinor } from './pickup';
import type { PickupMode, PickupQuantities } from './pickup';

const AMOUNT_NOT_VALID = 'Enter the amount as a number such as 240 or 240.50.';
const SPLIT_NOT_POSITIVE = 'Enter a positive Cash amount and a positive UPI amount.';
const RECOVERY_UNAVAILABLE = 'The saved payment or pickup could not be read. Reopen the app before trying again.';

export type PickupMethod = CounterPaymentMethod | 'split' | 'none';

type Payment =
  | { kind: 'single'; input: CounterRecordPaymentInput }
  | { kind: 'split'; input: CounterRecordSplitPaymentInput };

interface PendingAction {
  payment: Payment | null;
  paymentRecorded: boolean;
  pieceIds: string[];
}

const pieces = (n: number) => `${n} ${n === 1 ? 'piece' : 'pieces'}`;
const balanceRequired = (amount: number) => `These are the last items. Take the whole balance first (${rupees(amount)} more).`;

/** Server responses that guarantee the requested action refused to write. Other failures can be retried. */
const refused = (error: unknown): boolean => {
  const message = error instanceof Error ? error.message : String(error);
  return /^(Order not found\.|Payment request key was already used for a different payment\.|(The split payment|Payment) cannot exceed the outstanding balance\.|Payments cannot be added to a (cancelled|trashed) order\.|That garment is not on this bill\.|This order was cancelled\. Nothing can be handed over\.|This order still has .+ to pay\. Take the payment before the last items go\.)$/.test(message);
};

export interface OrderPickup {
  mode: PickupMode;
  setMode(mode: PickupMode): void;
  quantities: PickupQuantities;
  setQuantity(itemId: string, quantity: number): void;
  going: number;
  left: number;
  amount: string;
  setAmount(text: string): void;
  method: PickupMethod;
  setMethod(value: PickupMethod): void;
  splitCash: string;
  setSplitCash(text: string): void;
  splitUpi: string;
  setSplitUpi(text: string): void;
  splitTotalMinor: number;
  splitRemainingMinor: number;
  pending: boolean;
  paymentRecorded: boolean;
  problem: string;
  action: string;
  busy: boolean;
  submit(): Promise<void>;
}

export const useOrderPickup = (o: {
  order: CounterSavedOrder;
  onOrder(order: CounterSavedOrder): void;
  onError(error: unknown): void;
  onNotice(message: string): void;
}): OrderPickup => {
  const { order } = o;
  const storageKey = `counter-order-action:${order.orderId}`;
  // Keep the exact IDs and payment key before an IPC call. They must survive an uncertain reply
  // and opening the order again, even when the refreshed balance or available pieces have changed.
  const [actionToRetry, setActionToRetry] = useState<PendingAction | 'unavailable' | null>(() => {
    try {
      const stored = JSON.parse(localStorage.getItem(storageKey) ?? 'null') as PendingAction | null;
      if (stored === null) return null;
      if (!Array.isArray(stored.pieceIds) || typeof stored.paymentRecorded !== 'boolean') return 'unavailable';
      if (stored.payment !== null && !stored.payment?.input?.idempotencyKey) return 'unavailable';
      return stored;
    } catch {
      return 'unavailable';
    }
  });
  const pending = actionToRetry && actionToRetry !== 'unavailable' ? actionToRetry : null;
  const [mode, setMode] = useState<PickupMode>('all');
  const [quantitiesChosen, setQuantitiesChosen] = useState<PickupQuantities>({});
  const [typed, setTyped] = useState<string | null>(null);
  const [method, setMethod] = useState<PickupMethod>('cash');
  const [splitCash, setSplitCash] = useState('');
  const [typedUpi, setTypedUpi] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const running = useRef(false);

  const quantities = mode === 'all' ? allQuantities(order.lines) : mode === 'some' ? quantitiesChosen : {};
  const going = piecesGoing(order.lines, quantities);
  const left = order.lines.reduce((sum, line) => sum + remaining(line), 0) - going;
  const finishing = finishesOrder(order.lines, quantities);
  const balance = Math.max(0, order.balanceMinor);
  const suggested = mode === 'payment' ? balance : suggestedPaymentMinor(order, quantities);
  const amount = typed ?? (suggested > 0 ? rupeesText(suggested) : '');
  const amountMinor = method === 'none' ? 0 : parsePaymentAmountMinor(amount);
  const cashMinor = parsePaymentAmountMinor(splitCash);
  const suggestedUpi = cashMinor && cashMinor < suggested ? rupeesText(suggested - cashMinor) : '';
  const splitUpi = typedUpi ?? suggestedUpi;
  const upiMinor = parsePaymentAmountMinor(splitUpi);
  const cash = cashMinor ?? 0;
  const upi = upiMinor ?? 0;
  const splitTotalMinor = cash + upi;
  const splitRemainingMinor = Math.max(0, balance - splitTotalMinor);
  const split = method === 'split';
  const payingMinor = split ? splitTotalMinor : (amountMinor ?? 0);

  const problemOf = (): string => {
    if (actionToRetry === 'unavailable') return RECOVERY_UNAVAILABLE;
    if (pending) return '';
    if (split) {
      if (cashMinor === null || upiMinor === null) return AMOUNT_NOT_VALID;
      if (cashMinor <= 0 || upiMinor <= 0) return SPLIT_NOT_POSITIVE;
      if (payingMinor > balance) return `The combined amount cannot be more than the balance of ${rupees(balance)}.`;
    } else {
      if (amountMinor === null) return AMOUNT_NOT_VALID;
      if (payingMinor > balance) return `The amount cannot be more than the balance of ${rupees(balance)}.`;
    }
    if (going === 0 && payingMinor === 0) {
      return mode === 'payment' ? 'Enter an amount to receive.' : 'Choose what the customer is collecting, or select Payment only.';
    }
    if (mode === 'some' && going === 0) return 'Choose what the customer is collecting, or select Payment only.';
    if (finishing && balance > payingMinor) return balanceRequired(balance - payingMinor);
    return '';
  };
  const problem = problemOf();
  const paying = split && cashMinor && upiMinor
    ? `Receive ${rupees(cashMinor)} Cash + ${rupees(upiMinor)} UPI`
    : !split && payingMinor > 0 ? `Receive ${rupees(payingMinor)}` : '';
  const handing = going > 0 ? `hand over ${pieces(going)}` : '';
  const action = pending
    ? (pending.payment && !pending.paymentRecorded ? 'Retry payment' : 'Retry pickup')
    : paying && handing ? `${paying} and ${handing}` : paying || (handing && `Hand over ${pieces(going)}`) || 'Confirm';

  const remember = (next: PendingAction | null) => {
    if (next) localStorage.setItem(storageKey, JSON.stringify(next));
    else localStorage.removeItem(storageKey);
    setActionToRetry(next);
  };

  const resetAmounts = () => {
    setTyped(null);
    setSplitCash('');
    setTypedUpi(null);
  };

  const newAction = (): PendingAction => {
    const pieceIds = selectedPieceIds(order.pieces, quantities);
    if (pieceIds.length !== going) throw new Error('The order changed. Reopen the bill and choose the garments again.');
    if (method === 'none' || payingMinor <= 0) return { payment: null, paymentRecorded: false, pieceIds };
    const idempotencyKey = crypto.randomUUID();
    const payment: Payment = method === 'split'
      ? { kind: 'split', input: { cashMinor: cash, upiMinor: upi, idempotencyKey } }
      : { kind: 'single', input: { amountMinor: payingMinor, method, idempotencyKey } };
    return { payment, paymentRecorded: false, pieceIds };
  };

  const submit = async () => {
    if (running.current || problem) return;
    running.current = true;
    setBusy(true);
    let operation = pending;
    try {
      if (!operation) {
        operation = newAction();
        remember(operation);
      }
      let current = order;
      if (operation.payment && !operation.paymentRecorded) {
        const { payment } = operation;
        current = payment.kind === 'split'
          ? await recordCounterSplitPayment(order.orderId, payment.input)
          : await recordCounterPayment(order.orderId, payment.input);
        o.onOrder(current);
        if (operation.pieceIds.length) {
          operation = { ...operation, paymentRecorded: true };
          remember(operation);
        }
      }
      if (operation.pieceIds.length) {
        current = await handOverCounterPieces(order.orderId, operation.pieceIds);
        o.onOrder(current);
      }
      remember(null);
      const paid = operation.payment;
      const received = paid?.kind === 'split'
        ? `Received ${rupees(paid.input.cashMinor + paid.input.upiMinor)} (${rupees(paid.input.cashMinor)} Cash + ${rupees(paid.input.upiMinor)} UPI).`
        : paid ? `Received ${rupees(paid.input.amountMinor)}.` : '';
      o.onNotice([
        received,
        operation.pieceIds.length ? `${pieces(operation.pieceIds.length)} handed over.` : '',
        current.status === 'collected' ? 'Order collected.' : '',
      ].filter(Boolean).join(' '));
      setMode('all');
      setQuantitiesChosen({});
      setMethod('cash');
      resetAmounts();
    } catch (error) {
      o.onError(error);
      if (operation && refused(error)) {
        try {
          remember(null);
          if (operation.paymentRecorded) {
            setMethod('cash');
            setTyped('');
          }
        } catch (storageError) { o.onError(storageError); }
      }
      try {
        const fresh = await getCounterOrder(order.orderId);
        if (fresh) o.onOrder(fresh);
      } catch (refetchError) { o.onError(refetchError); }
    } finally {
      running.current = false;
      setBusy(false);
    }
  };

  return {
    mode,
    setMode: value => {
      setMode(value);
      if (value !== 'some' && method === 'none') setMethod('cash');
      resetAmounts();
    },
    quantities,
    setQuantity: (itemId, quantity) => setQuantitiesChosen(current => ({ ...current, [itemId]: quantity })),
    going,
    left,
    amount,
    setAmount: setTyped,
    method,
    setMethod,
    splitCash,
    setSplitCash,
    splitUpi,
    setSplitUpi: setTypedUpi,
    splitTotalMinor,
    splitRemainingMinor,
    pending: pending !== null,
    paymentRecorded: pending?.paymentRecorded ?? false,
    problem,
    action,
    busy,
    submit,
  };
};
