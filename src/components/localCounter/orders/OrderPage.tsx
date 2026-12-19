import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { useState } from 'react';
import type { CounterCatalogue, CounterSavedOrder } from '@/lib/localFirst/counter';
import { pickupLabel, pickupState } from '@/lib/localFirst/orders/pickup';
import { useOrderPickup } from '@/lib/localFirst/orders/useOrderPickup';
import type { PickupMethod } from '@/lib/localFirst/orders/useOrderPickup';
import { formatShopDateTime, methodText } from '@/lib/localFirst/salesRange';
import { money } from '../ui';
import { EditBill } from './EditBill';
import { PickupItems } from './PickupItems';
import { TrashActions } from './TrashActions';

const METHODS: Array<{ value: PickupMethod; label: string }> = [
  { value: 'cash', label: 'Cash' },
  { value: 'upi', label: 'UPI' },
  { value: 'split', label: 'Cash + UPI' },
];
const OTHER_METHODS: Array<{ value: PickupMethod; label: string }> = [
  { value: 'card', label: 'Card' },
  { value: 'other', label: 'Other' },
];

export interface OrderPageProps {
  order: CounterSavedOrder;
  isAdmin: boolean;
  /** The rate card, for the admin's Edit bill screen. Without it the bill cannot be edited. */
  catalogue?: CounterCatalogue | null;
  busy: boolean;
  /** Where Back goes, as words: "Orders", "Dashboard" ... */
  backLabel: string;
  onBack(): void;
  /** Replace the open order with a fresher copy. */
  onOrder(order: CounterSavedOrder): void;
  onError(error: unknown): void;
  onNotice(message: string): void;
  /** Show every bill of this customer. */
  onCustomer(phone: string): void;
  onPreviewBill(): void;
  onReprintBill(): void;
  /** Print the tags again, for tags the shop misplaced. */
  onReprintTags(): void;
  /** The bill and tag print jobs of this order, to retry one or pick single tags. */
  onOpenPrints(): void;
  onTrash(): void;
  onRequestTrash(reason: string): void;
}

/**
 * One order: its lines, what has been paid, and the pickup box. A customer may take some lines now and
 * the rest later, paying any amount each time; the last lines need the whole bill paid.
 */
export const OrderPage = ({ order, isAdmin, catalogue = null, busy, backLabel, onBack, onOrder, onError, onNotice, onCustomer, onPreviewBill, onReprintBill, onReprintTags, onOpenPrints, onTrash, onRequestTrash }: OrderPageProps) => {
  const pickup = useOrderPickup({ order, onOrder, onError, onNotice });
  const [editing, setEditing] = useState(false);
  const pieceCount = order.lines.reduce((sum, line) => sum + line.pieceCount, 0);
  const handedOverCount = order.lines.reduce((sum, line) => sum + line.handedOverCount, 0);
  const state = pickupState({ status: order.status, pieceCount, handedOverCount });
  const open = state === 'waiting' || state === 'part';
  const working = busy || pickup.busy;
  const pickupLocked = working || pickup.pending;

  const paymentMethod = (method: typeof METHODS[number]) => (
    <button key={method.value} type="button" className="counter-touch" aria-pressed={pickup.method === method.value} disabled={working} onClick={() => pickup.setMethod(method.value)}>{method.label}</button>
  );

  if (editing && catalogue) {
    return <EditBill order={order} catalogue={catalogue} onSaved={saved => { onOrder(saved); setEditing(false); }} onCancel={() => setEditing(false)} onError={onError} onNotice={onNotice} />;
  }

  return (
    <section className="counter-page counter-order-detail" aria-label="Order detail">
      <header className="counter-detail-head">
        <Button variant="outline" className="counter-touch" onClick={onBack}>{`← ${backLabel}`}</Button>
        <div>
          <h1>{order.orderNumber}</h1>
          <p>
            <button type="button" className="counter-link counter-customer-link" onClick={() => onCustomer(order.customerPhone)}>{order.customerName}</button>
            {` · ${order.customerPhone}`}
          </p>
          <p>{`Received ${formatShopDateTime(order.receivedAt)}`}</p>
          <span className={`counter-pickup-chip ${state}`}>{pickupLabel(state)}</span>
        </div>
        <div className="counter-detail-actions">
          <Button variant="outline" className="counter-touch" disabled={working} onClick={onPreviewBill}>Preview bill</Button>
          <Button variant="outline" className="counter-touch" disabled={working} onClick={onReprintBill}>Reprint bill</Button>
          {order.pieces.some(piece => piece.tagged) && <Button variant="outline" className="counter-touch" disabled={working} onClick={onReprintTags}>Reprint tags</Button>}
          <Button variant="outline" className="counter-touch" disabled={working} onClick={onOpenPrints}>Print status</Button>
          {isAdmin && catalogue && state !== 'cancelled' && <Button variant="outline" className="counter-touch" disabled={pickupLocked} onClick={() => setEditing(true)}>Edit bill</Button>}
          <TrashActions isAdmin={isAdmin} busy={pickupLocked} onTrash={onTrash} onRequestTrash={onRequestTrash} />
        </div>
      </header>

      {state === 'cancelled' && <p className="counter-cancelled-banner" role="status">This order was cancelled. Nothing can be paid or handed over.</p>}
      {state === 'collected' && <p role="status">{`Collected ${formatShopDateTime(order.collectedAt)}`}</p>}

      <PickupItems order={order} open={open && !pickup.pending} working={working} pickup={pickup} />

      <section className="counter-money" aria-label="Payment">
        <div><span>Total</span><strong>{money(order.totalMinor)}</strong></div>
        <div><span>Paid</span><strong>{money(order.paidMinor)}</strong></div>
        <div><span>Balance</span><strong>{money(Math.max(0, order.balanceMinor))}</strong></div>
        {order.payments.length > 0 && <ul aria-label="Payment history">
          {order.payments.map(payment => (
            <li key={payment.id}>
              <span>{formatShopDateTime(payment.at)}</span>
              <span>{methodText(payment.method)}</span>
              {payment.voided && <span>Cancelled</span>}
              <strong>{money(payment.amountMinor)}</strong>
            </li>
          ))}
        </ul>}
        {(open || pickup.pending) && (
          <div className="counter-money-form">
            {pickup.pending ? (
              <p role="status">{pickup.paymentRecorded
                ? 'Payment is saved. Retry the pickup to confirm it.'
                : 'Retry the saved action to confirm it before taking another payment or pickup.'}</p>
            ) : (
              <>
                <div className="flex flex-wrap gap-2" role="group" aria-label="Payment method">
                  {METHODS.map(paymentMethod)}
                  {pickup.mode === 'some' && paymentMethod({ value: 'none', label: 'No payment today' })}
                </div>
                <details>
                  <summary>Other payment methods</summary>
                  <div className="mt-2 flex flex-wrap gap-2">{OTHER_METHODS.map(paymentMethod)}</div>
                </details>
                {pickup.method === 'split' ? (
                  <>
                    <Label htmlFor="pickup-cash">Cash amount (₹)</Label>
                    <Input id="pickup-cash" inputMode="decimal" placeholder="0" value={pickup.splitCash} disabled={working} onChange={event => pickup.setSplitCash(event.target.value)} />
                    <Label htmlFor="pickup-upi">UPI amount (₹)</Label>
                    <Input id="pickup-upi" inputMode="decimal" placeholder="0" value={pickup.splitUpi} disabled={working} onChange={event => pickup.setSplitUpi(event.target.value)} />
                    <div className="counter-split-summary">
                      <div><span>Combined</span><strong>{money(pickup.splitTotalMinor)}</strong></div>
                      <div><span>Remaining balance</span><strong>{money(pickup.splitRemainingMinor)}</strong></div>
                    </div>
                  </>
                ) : pickup.method !== 'none' && (
                  <>
                    <Label htmlFor="pickup-amount">Amount received now (₹)</Label>
                    <Input id="pickup-amount" inputMode="decimal" placeholder="0" value={pickup.amount} disabled={working} onChange={event => pickup.setAmount(event.target.value)} />
                  </>
                )}
              </>
            )}
            {pickup.problem && <p role="alert" className="text-sm font-semibold text-red-700">{pickup.problem}</p>}
            <Button className="counter-touch" disabled={working || pickup.problem !== ''} onClick={() => void pickup.submit()}>{pickup.busy ? 'Saving…' : pickup.action}</Button>
          </div>
        )}
      </section>
    </section>
  );
};
