// @vitest-environment jsdom
import React from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { CustomersPage } from './CustomersPage';
import type { CounterAccount, CounterOrderSummary } from '@/lib/localFirst/counter';
import type { OfficeCustomer } from '@/lib/localFirst/office';

const api = vi.hoisted(() => ({
  listOfficeCustomers: vi.fn(), getOfficeCustomer: vi.fn(), createOfficeCustomer: vi.fn(),
  updateOfficeCustomer: vi.fn(), deleteOfficeCustomer: vi.fn(),
}));
vi.mock('@/lib/localFirst/office', () => api);

const staff: CounterAccount = { id: 's1', fullName: 'Clerk', role: 'staff', active: true };
const admin: CounterAccount = { id: 'a1', fullName: 'Owner', role: 'admin', active: true };
const rahul: OfficeCustomer = {
  id: 'c1', customerCode: 'C-1111', name: 'Rahul Patil', phone: '9876543210', alternatePhone: '9123456789',
  address: '12 MG Road', customerType: 'student', notes: 'Prefers starch', createdAt: '2026-01-01T00:00:00Z',
  orderCount: 2, billedMinor: 123456, spentMinor: 100000, lastOrderAt: '2026-01-31T10:00:00.000Z', hasDiscountRule: true,
};
const priya: OfficeCustomer = {
  id: 'c2', customerCode: 'C-2222', name: 'Priya Shah', phone: '9000000001', alternatePhone: null, address: null,
  customerType: 'regular', notes: null, createdAt: '2026-01-01T00:00:00Z', orderCount: 0, billedMinor: 0, spentMinor: 0, lastOrderAt: null, hasDiscountRule: false,
};
const firstPage = Array.from({ length: 100 }, (_, index) => ({ ...priya, id: `customer-${index}`, name: `Person ${index}` }));
const order: CounterOrderSummary = {
  id: 'o1', orderNumber: 'LA-2026-00007', customerName: 'Rahul Patil', customerPhone: '9876543210', status: 'ready_for_pickup',
  receivedAt: '2026-01-31T10:00:00.000Z', promisedAt: null, totalMinor: 25000, paidMinor: 10000, balanceMinor: 15000, pieceCount: 3,
};

const setup = (account: CounterAccount = staff, initialRanking?: { customerId?: string }) => {
  const props = { account, onError: vi.fn(), onNotice: vi.fn(), onOpenOrder: vi.fn() };
  render(<CustomersPage {...props} initialRanking={initialRanking} />);
  return props;
};
const open = async (name: string) => { fireEvent.click(await screen.findByRole('button', { name })); return await screen.findByLabelText('Customer details'); };

beforeEach(() => {
  vi.clearAllMocks();
  api.listOfficeCustomers.mockResolvedValue([rahul, priya]);
  api.getOfficeCustomer.mockImplementation(async (id: string) => ({ customer: id === 'c1' ? rahul : priya, recentOrders: id === 'c1' ? [order] : [] }));
  api.createOfficeCustomer.mockResolvedValue({ ...priya, id: 'new' });
  api.updateOfficeCustomer.mockResolvedValue(rahul);
  api.deleteOfficeCustomer.mockResolvedValue(undefined);
});
afterEach(cleanup);

describe('CustomersPage', () => {
  it('lists customers with order count, total billed and last order', async () => {
    setup();
    const row = (await screen.findByRole('button', { name: 'Rahul Patil' })).closest('tr') as HTMLElement;
    expect(within(row).getByText('9876543210')).toBeTruthy();
    expect(within(row).getByText('2')).toBeTruthy();
    expect(within(row).getByText('₹1,234.56')).toBeTruthy();
    expect(within(row).getByText('31 Jan 2026')).toBeTruthy();
    expect(within(row).getByText('Discount')).toBeTruthy();
    const other = screen.getByRole('button', { name: 'Priya Shah' }).closest('tr') as HTMLElement;
    expect(within(other).getByText('—')).toBeTruthy();
    expect(within(other).queryByText('Discount')).toBeNull();
  });

  it('searches as the operator types and explains empty results', async () => {
    api.listOfficeCustomers.mockImplementation(async (search: string) => (search === '' ? [rahul] : []));
    setup();
    await screen.findByRole('button', { name: 'Rahul Patil' });
    fireEvent.change(screen.getByLabelText('Search customers'), { target: { value: '  zzz ' } });
    await screen.findByText('No customers match those filters.');
    expect(api.listOfficeCustomers).toHaveBeenLastCalledWith('zzz', 0, 101, { sort: 'name', repeatOnly: false, period: 'allTime' });
  });

  it('explains an empty customer book', async () => {
    api.listOfficeCustomers.mockResolvedValue([]);
    setup();
    await screen.findByText(/No customers yet/);
  });

  it('browses past the first 100 customers and returns to page one', async () => {
    api.listOfficeCustomers
      .mockResolvedValueOnce([...firstPage, priya])
      .mockResolvedValueOnce([priya])
      .mockResolvedValueOnce([...firstPage, priya]);
    setup();
    await screen.findByRole('button', { name: 'Person 99' });
    expect(screen.queryByRole('button', { name: priya.name })).toBeNull();
    expect((screen.getByRole('button', { name: 'Previous page' }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole('button', { name: 'Next page' }));
    await screen.findByRole('button', { name: priya.name });
    expect(screen.getByText('Page 2')).toBeTruthy();
    expect((screen.getByRole('button', { name: 'Next page' }) as HTMLButtonElement).disabled).toBe(true);
    expect(api.listOfficeCustomers).toHaveBeenLastCalledWith('', 100, 101, { sort: 'name', repeatOnly: false, period: 'allTime' });
    fireEvent.click(screen.getByRole('button', { name: 'Previous page' }));
    await screen.findByRole('button', { name: 'Person 99' });
    expect(screen.getByText('Page 1')).toBeTruthy();
  });

  it.each([
    { name: 'search', apply: () => fireEvent.change(screen.getByLabelText('Search customers'), { target: { value: ' Shah ' } }), search: 'Shah', sort: 'name', repeatOnly: false },
    { name: 'highest spenders view', apply: () => fireEvent.click(screen.getByRole('button', { name: 'Highest spenders' })), search: '', sort: 'top', repeatOnly: false },
    { name: 'most frequent view', apply: () => fireEvent.click(screen.getByRole('button', { name: 'Most frequent' })), search: '', sort: 'mostOrders', repeatOnly: false },
    { name: 'repeat customers view', apply: () => fireEvent.click(screen.getByRole('button', { name: 'Repeat customers' })), search: '', sort: 'top', repeatOnly: true },
  ])('starts at page one when the $name changes', async ({ apply, search, sort, repeatOnly }) => {
    api.listOfficeCustomers
      .mockResolvedValueOnce([...firstPage, priya])
      .mockResolvedValueOnce([priya])
      .mockResolvedValueOnce([]);
    setup();
    fireEvent.click(await screen.findByRole('button', { name: 'Next page' }));
    await screen.findByRole('button', { name: priya.name });
    apply();
    await screen.findByText('No customers match those filters.');
    expect(api.listOfficeCustomers).toHaveBeenLastCalledWith(search, 0, 101, { sort, repeatOnly, period: 'allTime' });
  });

  it('opens the requested ranking and profile and displays actual spending', async () => {
    setup(staff, { customerId: rahul.id });
    const detail = await screen.findByLabelText('Customer details');
    expect(within(detail).getByRole('heading', { name: rahul.name })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Highest spenders' }).getAttribute('aria-pressed')).toBe('true');
    expect((screen.getByLabelText('Period') as HTMLSelectElement).value).toBe('allTime');
    const row = (await screen.findByRole('button', { name: rahul.name })).closest('tr') as HTMLElement;
    expect(within(row).getByText('1')).toBeTruthy();
    expect(within(row).getByText('₹1,000.00')).toBeTruthy();
    expect(within(row).queryByText('₹1,234.56')).toBeNull();
    expect(within(detail).getByText('₹1,000.00')).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: 'All customers' }));
    expect(screen.queryByLabelText('Period')).toBeNull();
    expect(await screen.findByRole('columnheader', { name: 'Billed' })).toBeTruthy();
    expect(api.listOfficeCustomers).toHaveBeenLastCalledWith('', 0, 101, { sort: 'name', repeatOnly: false, period: 'allTime' });
  });

  it('shows rank across pages and refreshes the rankings from page one when the period changes', async () => {
    api.listOfficeCustomers.mockResolvedValueOnce([...firstPage, rahul]).mockResolvedValueOnce([rahul]);
    setup(staff, {});
    fireEvent.click(await screen.findByRole('button', { name: 'Next page' }));
    const row = (await screen.findByRole('button', { name: rahul.name })).closest('tr') as HTMLElement;
    expect(within(row).getByText('101')).toBeTruthy();
    const period = screen.getByLabelText('Period');
    for (const value of ['thisMonth', 'lastThreeMonths', 'thisYear', 'allTime']) {
      fireEvent.change(period, { target: { value } });
      await waitFor(() => expect(api.listOfficeCustomers).toHaveBeenLastCalledWith('', 0, 101, { sort: 'top', repeatOnly: false, period: value }));
    }
  });

  it.each(['success', 'failure'])('ignores a stale search %s after newer results are shown', async (outcome) => {
    let finishStaleRequest: () => void;
    api.listOfficeCustomers.mockReturnValueOnce(new Promise<OfficeCustomer[]>((resolve, reject) => {
      finishStaleRequest = outcome === 'success' ? () => resolve([priya]) : () => reject(new Error('Old search failed'));
    })).mockResolvedValueOnce([rahul]);
    const { onError } = setup();
    fireEvent.change(screen.getByLabelText('Search customers'), { target: { value: 'Rahul' } });
    await screen.findByRole('button', { name: rahul.name });
    await act(async () => finishStaleRequest());
    expect(screen.getByRole('button', { name: rahul.name })).toBeTruthy();
    expect(screen.queryByRole('button', { name: priya.name })).toBeNull();
    expect(onError).not.toHaveBeenCalled();
  });

  it('shows the customer detail and opens an order from the recent orders', async () => {
    const props = setup();
    const detail = await open('Rahul Patil');
    expect(within(detail).getByText('C-1111 · Student')).toBeTruthy();
    for (const text of ['9123456789', '12 MG Road', 'Prefers starch', '₹1,234.56']) expect(within(detail).getByText(text)).toBeTruthy();
    expect(within(detail).getByText('Ready for pickup')).toBeTruthy();
    expect(within(detail).getByText('₹150.00')).toBeTruthy();
    expect(within(detail).getByText(/automatic discount/)).toBeTruthy();
    fireEvent.click(within(detail).getByRole('button', { name: 'LA-2026-00007' }));
    expect(props.onOpenOrder).toHaveBeenCalledWith('o1');
  });

  it('shows a customer without optional details or orders', async () => {
    setup();
    const detail = await open('Priya Shah');
    expect(within(detail).getByText('No orders yet.')).toBeTruthy();
    expect(within(detail).queryByText('Alternate')).toBeNull();
    expect(within(detail).queryByText('Address')).toBeNull();
    expect(within(detail).queryByText('Notes')).toBeNull();
    expect(within(detail).queryByText(/automatic discount/)).toBeNull();
  });

  it('keeps delete controls away from staff', async () => {
    setup(staff);
    const detail = await open('Rahul Patil');
    expect(within(detail).getByRole('button', { name: 'Edit' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Delete' })).toBeNull();
    expect(screen.queryByText(/cannot be deleted/)).toBeNull();
  });

  it('adds a customer with trimmed fields and blank options left out', async () => {
    const props = setup();
    await screen.findByRole('button', { name: 'Rahul Patil' });
    fireEvent.click(screen.getByRole('button', { name: 'Add customer' }));
    const form = await screen.findByRole('form', { name: 'Add customer' });
    fireEvent.change(within(form).getByLabelText('Name'), { target: { value: ' Neha Rao ' } });
    fireEvent.change(within(form).getByLabelText('Mobile number'), { target: { value: ' +91 98765 00000 ' } });
    fireEvent.change(within(form).getByLabelText('Customer type'), { target: { value: 'hostel' } });
    fireEvent.click(within(form).getByRole('button', { name: 'Save customer' }));
    await waitFor(() => expect(api.createOfficeCustomer).toHaveBeenCalledWith({
      name: 'Neha Rao', phone: '+91 98765 00000', alternatePhone: undefined, address: undefined, customerType: 'hostel', notes: undefined,
    }));
    await waitFor(() => expect(props.onNotice).toHaveBeenCalledWith('Customer added.'));
    expect(screen.queryByRole('form', { name: 'Add customer' })).toBeNull();
    await waitFor(() => expect(api.getOfficeCustomer).toHaveBeenCalledWith('new'));
    expect(api.listOfficeCustomers.mock.calls.length).toBeGreaterThan(1);
  });

  it('reports a save failure and keeps the form open', async () => {
    api.createOfficeCustomer.mockRejectedValue(new Error('A customer with this name and phone number already exists.'));
    const props = setup();
    await screen.findByRole('button', { name: 'Rahul Patil' });
    fireEvent.click(screen.getByRole('button', { name: 'Add customer' }));
    fireEvent.change(screen.getByLabelText('Name'), { target: { value: 'Dup' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save customer' }));
    await waitFor(() => expect(props.onError).toHaveBeenCalledWith(expect.objectContaining({ message: expect.stringContaining('already exists') })));
    expect(screen.getByRole('form', { name: 'Add customer' })).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(screen.queryByRole('form', { name: 'Add customer' })).toBeNull();
  });

  it('edits a customer and sends every field', async () => {
    const props = setup(admin);
    const detail = await open('Rahul Patil');
    fireEvent.click(within(detail).getByRole('button', { name: 'Edit' }));
    const form = await screen.findByRole('form', { name: 'Edit customer' });
    expect((within(form).getByLabelText('Name') as HTMLInputElement).disabled).toBe(false);
    fireEvent.change(within(form).getByLabelText('Address (optional)'), { target: { value: '' } });
    fireEvent.change(within(form).getByLabelText('Notes (optional)'), { target: { value: 'New note' } });
    fireEvent.change(within(form).getByLabelText('Alternate mobile (optional)'), { target: { value: '9222222222' } });
    fireEvent.click(within(form).getByRole('button', { name: 'Save customer' }));
    await waitFor(() => expect(api.updateOfficeCustomer).toHaveBeenCalledWith('c1', {
      name: 'Rahul Patil', phone: '9876543210', alternatePhone: '9222222222', address: undefined, customerType: 'student', notes: 'New note',
    }));
    await waitFor(() => expect(props.onNotice).toHaveBeenCalledWith('Customer updated.'));
  });

  it('locks name and mobile for staff when the customer has a discount', async () => {
    setup(staff);
    fireEvent.click(within(await open('Rahul Patil')).getByRole('button', { name: 'Edit' }));
    const form = await screen.findByRole('form', { name: 'Edit customer' });
    expect((within(form).getByLabelText('Name') as HTMLInputElement).disabled).toBe(true);
    expect((within(form).getByLabelText('Mobile number') as HTMLInputElement).disabled).toBe(true);
    expect(within(form).getByText(/only the administrator can change the name/)).toBeTruthy();
    expect((within(form).getByLabelText('Address (optional)') as HTMLInputElement).disabled).toBe(false);
  });

  it('leaves name and mobile open for staff on a customer without a discount', async () => {
    setup(staff);
    fireEvent.click(within(await open('Priya Shah')).getByRole('button', { name: 'Edit' }));
    const form = await screen.findByRole('form', { name: 'Edit customer' });
    expect((within(form).getByLabelText('Name') as HTMLInputElement).disabled).toBe(false);
    expect(within(form).queryByText(/only the administrator/)).toBeNull();
  });

  it('returns to the preceding page after an administrator deletes the last customer on a page', async () => {
    api.listOfficeCustomers
      .mockResolvedValueOnce([...firstPage, priya])
      .mockResolvedValueOnce([priya])
      .mockResolvedValueOnce([])
      .mockResolvedValueOnce(firstPage);
    const props = setup(admin);
    fireEvent.click(await screen.findByRole('button', { name: 'Next page' }));
    const detail = await open('Priya Shah');
    fireEvent.click(within(detail).getByRole('button', { name: 'Delete' }));
    fireEvent.change(screen.getByLabelText('Reason'), { target: { value: 'Duplicate entry' } });
    fireEvent.click(screen.getByRole('button', { name: 'Confirm delete' }));
    await waitFor(() => expect(api.deleteOfficeCustomer).toHaveBeenCalledWith('c2', 'Duplicate entry'));
    await waitFor(() => expect(props.onNotice).toHaveBeenCalledWith('Customer deleted.'));
    await waitFor(() => expect(screen.queryByLabelText('Customer details')).toBeNull());
    await screen.findByRole('button', { name: 'Person 99' });
    expect(screen.queryByRole('button', { name: 'Next page' })).toBeNull();
  });

  it('warns the administrator that a customer with orders cannot be deleted, and shows a refusal', async () => {
    api.deleteOfficeCustomer.mockRejectedValue(new Error('This customer has 2 order(s)'));
    const props = setup(admin);
    const detail = await open('Rahul Patil');
    expect(within(detail).getByText(/orders are never deleted/)).toBeTruthy();
    fireEvent.click(within(detail).getByRole('button', { name: 'Delete' }));
    fireEvent.change(screen.getByLabelText('Reason'), { target: { value: 'Cleaning up' } });
    fireEvent.click(screen.getByRole('button', { name: 'Confirm delete' }));
    await waitFor(() => expect(props.onError).toHaveBeenCalled());
    expect(props.onNotice).not.toHaveBeenCalled();
    expect(screen.getByLabelText('Customer details')).toBeTruthy();
  });

  it('opens the add form instead of a selected customer and back', async () => {
    setup();
    await open('Rahul Patil');
    fireEvent.click(screen.getByRole('button', { name: 'Add customer' }));
    expect(screen.queryByLabelText('Customer details')).toBeNull();
    fireEvent.click(await screen.findByRole('button', { name: 'Cancel' }));
    fireEvent.click(screen.getByRole('button', { name: 'Priya Shah' }));
    await screen.findByLabelText('Customer details');
    fireEvent.click(screen.getByRole('button', { name: 'Add customer' }));
    fireEvent.click(screen.getByRole('button', { name: 'Rahul Patil' }));
    await screen.findByLabelText('Customer details');
    expect(screen.queryByRole('form', { name: 'Add customer' })).toBeNull();
  });

  it('reports a page load failure and lets the customer return to the previous page', async () => {
    api.listOfficeCustomers
      .mockResolvedValueOnce([...firstPage, priya])
      .mockRejectedValueOnce(new Error('db down'))
      .mockResolvedValueOnce([...firstPage, priya]);
    const props = setup();
    fireEvent.click(await screen.findByRole('button', { name: 'Next page' }));
    await waitFor(() => expect(props.onError).toHaveBeenCalledWith(expect.objectContaining({ message: 'db down' })));
    fireEvent.click(screen.getByRole('button', { name: 'Previous page' }));
    await screen.findByRole('button', { name: 'Person 99' });
  });

  it('passes detail load failures to the shell', async () => {
    api.getOfficeCustomer.mockRejectedValue(new Error('read failed'));
    const props = setup();
    fireEvent.click(await screen.findByRole('button', { name: 'Rahul Patil' }));
    await waitFor(() => expect(props.onError).toHaveBeenCalledWith(expect.objectContaining({ message: 'read failed' })));
  });
});
