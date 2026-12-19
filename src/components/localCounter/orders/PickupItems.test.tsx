// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { PickupItems } from './PickupItems';
import type { CounterOrderLine } from '@/lib/localFirst/counter';

const shirt: CounterOrderLine = {
  itemId: 'shirts', garmentId: 'shirt', serviceId: 'iron', garment: 'Shirt', service: 'Iron',
  quantity: 3, pieceCount: 3, handedOverCount: 1, unitPriceMinor: 1000, lineTotalMinor: 3000,
};
const saree: CounterOrderLine = {
  itemId: 'sarees', garmentId: 'saree', serviceId: 'dry', garment: 'Saree', service: 'Dry Clean',
  quantity: 1, pieceCount: 1, handedOverCount: 1, unitPriceMinor: 10000, lineTotalMinor: 10000,
};
const order = { lines: [shirt, saree] };
const more = () => screen.getByRole('button', { name: 'Collect one more Shirt · Iron' }) as HTMLButtonElement;
const fewer = () => screen.getByRole('button', { name: 'Collect one fewer Shirt · Iron' }) as HTMLButtonElement;
const shirtCells = () => within(screen.getByRole('row', { name: /Shirt · Iron/ })).getAllByRole('cell').map(cell => cell.textContent);

afterEach(cleanup);

describe('PickupItems', () => {
  it('makes all three actions visible and previews the collection of all waiting garments', () => {
    const setMode = vi.fn();
    render(<PickupItems order={order} open working={false} pickup={{
      mode: 'all', setMode, quantities: { shirts: 2 }, setQuantity: vi.fn(), going: 2, left: 0,
    }} />);
    expect(screen.getByRole('button', { name: 'Collect all' }).getAttribute('aria-pressed')).toBe('true');
    expect(shirtCells()).toEqual(['3', '1', '2', '0']);
    expect(screen.getByRole('status').textContent).toBe('2 garments being collected · 0 remaining');
    fireEvent.click(screen.getByRole('button', { name: 'Collect some' }));
    fireEvent.click(screen.getByRole('button', { name: 'Payment only' }));
    expect(setMode.mock.calls).toEqual([['some'], ['payment']]);
  });

  it('adjusts one shirt at a time and previews how many stay at the shop', () => {
    const setQuantity = vi.fn();
    render(<PickupItems order={order} open working={false} pickup={{
      mode: 'some', setMode: vi.fn(), quantities: { shirts: 1 }, setQuantity, going: 1, left: 1,
    }} />);
    expect(shirtCells()).toEqual(['3', '1', '−1+', '1']);
    expect(screen.getByRole('status').textContent).toBe('1 garment being collected · 1 remaining');
    expect(screen.getAllByRole('button', { name: /Collect one more/ })).toHaveLength(1);
    fireEvent.click(more());
    fireEvent.click(fewer());
    expect(setQuantity.mock.calls).toEqual([['shirts', 2], ['shirts', 0]]);
  });

  it('disables quantity changes outside the available range and during a save', () => {
    const pickup = { mode: 'some' as const, setMode: vi.fn(), quantities: {}, setQuantity: vi.fn(), going: 0, left: 2 };
    const view = render(<PickupItems order={order} open working={false} pickup={pickup} />);
    expect(fewer().disabled).toBe(true);
    expect(more().disabled).toBe(false);
    view.rerender(<PickupItems order={order} open working={false} pickup={{ ...pickup, quantities: { shirts: 2 }, going: 2, left: 0 }} />);
    expect(fewer().disabled).toBe(false);
    expect(more().disabled).toBe(true);
    view.rerender(<PickupItems order={order} open working pickup={{ ...pickup, quantities: { shirts: 1 }, going: 1, left: 1 }} />);
    expect(fewer().disabled).toBe(true);
    expect(more().disabled).toBe(true);
    expect(screen.getAllByRole('button').every(button => (button as HTMLButtonElement).disabled)).toBe(true);
  });

  it.each([true, false])('shows a read-only garment list with open=%s', open => {
    render(<PickupItems order={order} open={open} working={false} pickup={{
      mode: 'payment', setMode: vi.fn(), quantities: {}, setQuantity: vi.fn(), going: 0, left: 2,
    }} />);
    expect(shirtCells()).toEqual(['3', '1', '2']);
    expect(screen.queryByRole('columnheader', { name: 'Collect now' })).toBeNull();
    expect(screen.queryByRole('status')).toBeNull();
    expect(Boolean(screen.queryByRole('button', { name: 'Payment only' }))).toBe(open);
  });
});
