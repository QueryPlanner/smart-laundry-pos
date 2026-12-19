import type { CounterOrderLine, CounterPiece } from '../counter';

/**
 * Pure rules for handing an order over in parts. A customer may take some pieces now and the rest later;
 * any part can go unpaid except the last, which needs the whole bill paid. Money is integer paise.
 */

/** Same output as `money` in `components/localCounter/ui.tsx` (en-IN, INR). */
const RUPEES = new Intl.NumberFormat('en-IN', { style: 'currency', currency: 'INR' });
export const rupees = (minor: number): string => RUPEES.format(minor / 100);

export type PickupState = 'waiting' | 'part' | 'collected' | 'cancelled';

const PICKUP_LABELS: Record<PickupState, string> = {
  waiting: 'Not collected',
  part: 'Part collected',
  collected: 'Collected',
  cancelled: 'Cancelled',
};

/** Where an order stands with the customer, from its status and how many pieces have gone. */
export const pickupState = (order: { status: string; pieceCount: number; handedOverCount: number }): PickupState => {
  if (order.status === 'cancelled') return 'cancelled';
  if (order.status === 'collected') return 'collected';
  return order.handedOverCount > 0 && order.handedOverCount < order.pieceCount ? 'part' : 'waiting';
};

export const pickupLabel = (state: PickupState): string => PICKUP_LABELS[state];

/** Pieces of a line still at the shop. */
export const remaining = (line: CounterOrderLine): number => Math.max(0, line.pieceCount - line.handedOverCount);

export type PickupQuantities = Record<string, number>;
export type PickupMode = 'all' | 'some' | 'payment';

export const allQuantities = (lines: CounterOrderLine[]): PickupQuantities =>
  Object.fromEntries(lines.map(line => [line.itemId, remaining(line)]));

export const chosenQuantity = (line: CounterOrderLine, quantities: PickupQuantities): number =>
  Math.min(remaining(line), Math.max(0, quantities[line.itemId] ?? 0));

export const piecesGoing = (lines: CounterOrderLine[], quantities: PickupQuantities): number =>
  lines.reduce((sum, line) => sum + chosenQuantity(line, quantities), 0);

/** True when this pickup takes everything still at the shop. */
export const finishesOrder = (lines: CounterOrderLine[], quantities: PickupQuantities): boolean => {
  const going = piecesGoing(lines, quantities);
  return going > 0 && going === lines.reduce((sum, line) => sum + remaining(line), 0);
};

/** Pick the earliest waiting pieces of each line. Native returns pieces in tag position order. */
export const selectedPieceIds = (pieces: CounterPiece[], quantities: PickupQuantities): string[] => {
  const unassigned = { ...quantities };
  const ids: string[] = [];
  for (const piece of pieces) {
    const count = unassigned[piece.itemId] ?? 0;
    if (piece.collectionMatched || count < 1) continue;
    ids.push(piece.id);
    unassigned[piece.itemId] = count - 1;
  }
  return ids;
};

/**
 * Suggest the selected garments' share of the discounted bill, capped at the outstanding balance.
 * The last hand-over asks for the whole balance.
 */
export const suggestedPaymentMinor = (
  order: { totalMinor: number; balanceMinor: number; lines: CounterOrderLine[] },
  quantities: PickupQuantities,
): number => {
  if (order.balanceMinor <= 0) return 0;
  if (finishesOrder(order.lines, quantities)) return order.balanceMinor;
  const subtotal = order.lines.reduce((sum, line) => sum + line.lineTotalMinor, 0);
  if (subtotal === 0) return 0;
  const chosenValue = order.lines
    .filter(line => line.pieceCount > 0)
    .reduce((sum, line) => sum + (line.lineTotalMinor * chosenQuantity(line, quantities)) / line.pieceCount, 0);
  return Math.min(order.balanceMinor, Math.round((chosenValue * order.totalMinor) / subtotal));
};
