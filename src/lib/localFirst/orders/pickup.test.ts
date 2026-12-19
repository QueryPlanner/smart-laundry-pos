import { describe, expect, it } from 'vitest';
import type { CounterOrderLine, CounterPiece } from '../counter';
import { allQuantities, chosenQuantity, finishesOrder, piecesGoing, pickupLabel, pickupState, remaining, rupees, selectedPieceIds, suggestedPaymentMinor } from './pickup';

const line = (itemId: string, pieceCount: number, lineTotalMinor: number, handedOverCount = 0): CounterOrderLine => ({
  itemId, garmentId: 'shirt', serviceId: 'iron', garment: 'Shirt', service: 'Iron', quantity: pieceCount, unitPriceMinor: lineTotalMinor / pieceCount, lineTotalMinor, pieceCount, handedOverCount,
});
// 3 shirts ironed (₹30) and 2 dry cleaned (₹200): ₹230 before any discount.
const iron = line('iron', 3, 3000);
const dry = line('dry', 2, 20000);

describe('rupees', () => {
  it('formats paise as Indian rupees', () => {
    expect(rupees(123456)).toBe('₹1,234.56');
  });
});

describe('pickupState', () => {
  it('reads cancelled and collected from the status, whatever the counts say', () => {
    expect(pickupState({ status: 'cancelled', pieceCount: 2, handedOverCount: 1 })).toBe('cancelled');
    expect(pickupState({ status: 'collected', pieceCount: 2, handedOverCount: 2 })).toBe('collected');
  });

  it('says part collected only when some, but not all, pieces have gone', () => {
    expect(pickupState({ status: 'received', pieceCount: 5, handedOverCount: 0 })).toBe('waiting');
    expect(pickupState({ status: 'received', pieceCount: 5, handedOverCount: 3 })).toBe('part');
    expect(pickupState({ status: 'ready', pieceCount: 5, handedOverCount: 5 })).toBe('waiting');
  });

  it('names every state in plain words', () => {
    expect(['waiting', 'part', 'collected', 'cancelled'].map(state => pickupLabel(state as never)))
      .toEqual(['Not collected', 'Part collected', 'Collected', 'Cancelled']);
  });
});

describe('lines still at the shop', () => {
  it('counts what is left of each line and never goes below zero', () => {
    expect(remaining(line('a', 3, 300, 1))).toBe(2);
    expect(remaining(line('a', 3, 300, 4))).toBe(0);
  });

  it('selects every piece still at the shop for collection in full', () => {
    expect(allQuantities([line('gone', 2, 200, 2), iron, dry])).toEqual({ gone: 0, iron: 3, dry: 2 });
  });

  it('clamps stale selections to the pieces still at the shop', () => {
    expect(chosenQuantity(line('a', 3, 300, 1), { a: 3 })).toBe(2);
    expect(chosenQuantity(line('a', 3, 300, 1), { a: -1 })).toBe(0);
  });

  it('counts the chosen pieces and knows when they are the last', () => {
    const partly = line('dry', 2, 20000, 1);
    expect(piecesGoing([iron, partly], { iron: 1, dry: 1 })).toBe(2);
    expect(piecesGoing([iron, partly], { dry: 2 })).toBe(1);
    expect(finishesOrder([iron, partly], { iron: 2, dry: 1 })).toBe(false);
    expect(finishesOrder([iron, partly], { iron: 3, dry: 1 })).toBe(true);
    expect(finishesOrder([line('gone', 1, 100, 1)], { gone: 1 }), 'nothing leaves').toBe(false);
  });
});

describe('selectedPieceIds', () => {
  it('takes only the requested waiting pieces from each line in tag order', () => {
    const piece = (itemId: string, position: number, collectionMatched = false): CounterPiece => ({
      id: `p${position}`, itemId, shortId: String(position), garmentId: 'shirt', garment: 'Shirt', service: itemId,
      position, total: 5, matched: collectionMatched, packingMatched: false, collectionMatched, tagged: true,
    });
    const pieces = [piece('iron', 1, true), piece('iron', 2), piece('dry', 3), piece('iron', 4), piece('other', 5)];
    const request = { iron: 1, dry: 1 };
    expect(selectedPieceIds(pieces, request)).toEqual(['p2', 'p3']);
    expect(request).toEqual({ iron: 1, dry: 1 });
  });
});

describe('suggestedPaymentMinor', () => {
  const order = { totalMinor: 23000, balanceMinor: 23000, lines: [iron, dry] };

  it('asks for the share of one garment from a combined line', () => {
    expect(suggestedPaymentMinor(order, { iron: 1 })).toBe(1000);
  });

  it('spreads a discount over the lines in proportion', () => {
    expect(suggestedPaymentMinor({ ...order, totalMinor: 20700, balanceMinor: 20700 }, { iron: 2, dry: 1 })).toBe(10800);
  });

  it('counts only the pieces of a line that are still at the shop', () => {
    const half = { ...order, lines: [iron, line('dry', 2, 20000, 1)] };
    expect(suggestedPaymentMinor(half, { dry: 2 })).toBe(10000);
  });

  it('asks for the whole balance when the chosen lines are the last ones', () => {
    expect(suggestedPaymentMinor({ ...order, balanceMinor: 20000 }, { iron: 3, dry: 2 })).toBe(20000);
  });

  it('never asks for more than the balance', () => {
    expect(suggestedPaymentMinor({ ...order, balanceMinor: 1000 }, { iron: 2 })).toBe(1000);
  });

  it('asks for nothing with nothing chosen, nothing owed, or a free bill', () => {
    expect(suggestedPaymentMinor(order, {})).toBe(0);
    expect(suggestedPaymentMinor({ ...order, balanceMinor: 0 }, { iron: 1 })).toBe(0);
    const free = { totalMinor: 0, balanceMinor: 100, lines: [line('a', 1, 0), line('b', 1, 0)] };
    expect(suggestedPaymentMinor(free, { a: 1 })).toBe(0);
    const pieceless = { totalMinor: 500, balanceMinor: 500, lines: [{ ...line('a', 1, 500), pieceCount: 0 }, line('b', 1, 500)] };
    expect(suggestedPaymentMinor(pieceless, { a: 1 })).toBe(0);
  });
});
