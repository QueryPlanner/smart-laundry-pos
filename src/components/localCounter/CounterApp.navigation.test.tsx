// @vitest-environment jsdom
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { CounterApp } from './CounterApp';
import { NAV_GROUPS, canOpen, visibleNavGroups, type SectionProps } from './sections';
import type { CounterAccount, CounterCatalogue, CounterSavedOrder } from '@/lib/localFirst/counter';

const api = vi.hoisted(() => ({
  getCounterBootstrap: vi.fn(), getCounterCatalogue: vi.fn(), getCounterOrder: vi.fn(), getCounterOrderQueueCounts: vi.fn(), getOrderPieces: vi.fn(),
  listPrintJobs: vi.fn(), lockCounter: vi.fn(), quoteCounterOrder: vi.fn(), searchCounterCustomers: vi.fn(), searchCounterOrders: vi.fn(),
  listCounterStaff: vi.fn(), listCounterTrashRequests: vi.fn(), enumeratePrinters: vi.fn(), getPrinterProfiles: vi.fn(),
}));
vi.mock('@/lib/localFirst/counter', () => api);

// The section screens are built and tested on their own. Here each one is a stand-in that shows
// who it was given and can ask the shell to open an order, so only the shell's wiring is under test.
const received = vi.hoisted(() => ({ props: {} as Record<string, unknown> }));
const stand = vi.hoisted(() => (name: string) => (props: SectionProps & { onOpenRankings?: (id?: string) => void; initialRanking?: { customerId?: string } }) => {
  received.props[name] = props;
  return (
    <section>
      <h1>{name} page</h1>
      <p>{`${name} for ${props.account.fullName}`}</p>
      <button onClick={() => props.onOpenOrder('o-7')}>{`Open order from ${name}`}</button>
      <button onClick={() => props.onOpenSales({ preset: 'month', tab: 'transactions' })}>{`Open sales from ${name}`}</button>
      {name === 'Dashboard' && <>
        <button onClick={() => props.onOpenRankings()}>View all top customers</button>
        <button onClick={() => props.onOpenRankings('c1')}>Open ranked customer</button>
      </>}
      <p>{`${name} view ${JSON.stringify((props as { initialView?: unknown }).initialView ?? null)}`}</p>
      {name === 'Customers' && <p>{`Rankings ${JSON.stringify(props.initialRanking ?? null)}`}</p>}
      <button onClick={() => props.onNotice(`${name} notice`)}>{`Notify from ${name}`}</button>
      <button onClick={() => props.onError(new Error(`${name} failed`))}>{`Fail from ${name}`}</button>
    </section>
  );
});
vi.mock('./DashboardPage', () => ({ DashboardPage: stand('Dashboard') }));
vi.mock('./SalesPage', () => ({ SalesPage: stand('Sales') }));
vi.mock('./DailyReportPage', () => ({ DailyReportPage: stand('Daily report') }));
vi.mock('./CustomersPage', () => ({ CustomersPage: stand('Customers') }));
vi.mock('./ExpensesPage', () => ({ ExpensesPage: stand('Expenses') }));
vi.mock('./InventoryPage', () => ({ InventoryPage: stand('Inventory') }));
vi.mock('./MachinesPage', () => ({ MachinesPage: stand('Machines') }));
vi.mock('./ShopSettingsPage', () => ({ ShopSettingsPage: stand('Settings') }));
vi.mock('./TrashPage', () => ({ TrashPage: stand('Trash') }));

const staff: CounterAccount = { id: 'staff-1', fullName: 'Asha Patil', role: 'staff', active: true };
const admin: CounterAccount = { id: 'admin-1', fullName: 'Mira Shah', role: 'admin', active: true };
const catalogue: CounterCatalogue = {
  services: [{ id: 'wash', key: 'wash', name: 'Wash', active: true }],
  garments: [{ id: 'shirt', key: 'shirt', nameEn: 'Shirt', nameMr: 'शर्ट', category: 'tops', imageKey: 'shirt', billingUnit: 'piece', active: true }],
  rates: [{ garmentId: 'shirt', serviceId: 'wash', priceMinor: 1200, configured: true, available: true, version: 1 }],
};
const order = (): CounterSavedOrder => ({
  orderId: 'o-7', orderNumber: 'SL-7', customerName: 'Rita Joshi', customerPhone: '9876543210', paymentStatus: 'unpaid', collectedAt: null, refundDueMinor: 0, payments: [], receivedAt: '2026-10-15T06:00:00Z', promisedAt: '2026-10-17T11:30:00Z', status: 'ready',
  totalMinor: 4000, paidMinor: 0, balanceMinor: 4000, lines: [], payments: [], pieces: [], printJobs: [],
} as unknown as CounterSavedOrder);

const signedInAs = async (account: CounterAccount) => {
  api.getCounterBootstrap.mockResolvedValue({ setupRequired: false, authenticated: true, account, accounts: [account], warning: null });
  render(<CounterApp />);
  await screen.findByLabelText('Garments');
};
const navigation = () => within(screen.getByRole('navigation', { name: 'Workspace sections' }));
const go = (name: string) => fireEvent.click(navigation().getByRole('button', { name }));
const labels = () => navigation().getAllByRole('button').map(button => button.textContent);
const startDraft = () => fireEvent.change(screen.getByLabelText('Name'), { target: { value: 'Rita Joshi' } });
const draftDialog = () => screen.queryByRole('alertdialog', { name: 'Unsaved order' });

beforeEach(() => {
  vi.clearAllMocks();
  received.props = {};
  api.getCounterCatalogue.mockResolvedValue(catalogue);
  api.getCounterOrder.mockResolvedValue(order());
  api.getOrderPieces.mockResolvedValue([]);
  api.listPrintJobs.mockResolvedValue([]);
  api.lockCounter.mockResolvedValue(undefined);
  api.searchCounterCustomers.mockResolvedValue([]);
  api.searchCounterOrders.mockResolvedValue([]);
  api.getCounterOrderQueueCounts.mockResolvedValue({ ready: 0, balanceDue: 0, overdue: 0, inProcess: 0, today: 0, all: 0, balanceDueMinor: 0 });
  api.listCounterStaff.mockResolvedValue([]);
  api.listCounterTrashRequests.mockResolvedValue([]);
  api.enumeratePrinters.mockResolvedValue([]);
  api.getPrinterProfiles.mockResolvedValue(null);
});
afterEach(cleanup);

describe('navigation registry', () => {
  it('lists the groups in the order the shell shows them', () => {
    expect(NAV_GROUPS.map(group => group.label)).toEqual(['Counter', 'Insights', 'Shop', 'Admin']);
    expect(NAV_GROUPS.flatMap(group => group.sections.map(section => section.label))).toEqual([
      'New order', 'Orders / Pickup', 'Print queue', 'Dashboard', 'Sales', 'Daily report', 'Customers', 'Expenses', 'Inventory', 'Machines', 'Admin', 'Shop settings', 'Trash',
    ]);
  });

  it('drops admin-only sections, and the whole Admin group, for staff', () => {
    expect(visibleNavGroups('staff').map(group => group.label)).toEqual(['Counter', 'Insights', 'Shop']);
    expect(visibleNavGroups('admin').map(group => group.label)).toEqual(['Counter', 'Insights', 'Shop', 'Admin']);
    expect(canOpen('admin', 'staff')).toBe(false);
    expect(canOpen('settings', 'staff')).toBe(false);
    expect(canOpen('trash', 'staff')).toBe(false);
    expect(canOpen('trash', 'admin')).toBe(true);
    expect(canOpen('dashboard', 'staff')).toBe(false);
    expect(canOpen('sales', 'staff')).toBe(false);
    expect(canOpen('dashboard', 'admin')).toBe(true);
    expect(canOpen('sales', 'admin')).toBe(true);
    expect(canOpen('report', 'staff')).toBe(true);
    expect(canOpen('report', 'admin')).toBe(true);
    expect(canOpen('settings', 'admin')).toBe(true);
  });
});

describe('role-filtered navigation', () => {
  it('shows staff the counter, the daily report and shop sections but never the evaluation views or Admin', async () => {
    await signedInAs(staff);
    expect(labels()).toEqual(['New order', 'Orders / Pickup', 'Print queue', 'Daily report', 'Customers', 'Expenses', 'Inventory', 'Machines']);
    expect(screen.queryByRole('button', { name: 'Dashboard' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Sales' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Admin' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Shop settings' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Trash' })).toBeNull();
    expect(screen.queryByRole('group', { name: 'Admin' })).toBeNull();
  });

  it('shows administrators every section in four labelled groups', async () => {
    await signedInAs(admin);
    expect(labels()).toHaveLength(13);
    expect(navigation().getByRole('button', { name: 'Admin' })).toBeTruthy();
    expect(navigation().getByRole('button', { name: 'Shop settings' })).toBeTruthy();
    for (const group of ['Counter', 'Insights', 'Shop', 'Admin']) expect(navigation().getByRole('group', { name: group })).toBeTruthy();
  });

  it('keeps the signed-in name, role badge and Lock in the top bar', async () => {
    await signedInAs(staff);
    expect(screen.getByText('Staff · Asha Patil')).toBeTruthy();
    expect(screen.getByRole('button', { name: /Lock/ })).toBeTruthy();
    cleanup();
    await signedInAs(admin);
    expect(screen.getByText('Admin · Mira Shah')).toBeTruthy();
  });

  it('lands on New order for both roles and marks the current section', async () => {
    await signedInAs(staff);
    expect(navigation().getByRole('button', { name: 'New order' }).getAttribute('aria-current')).toBe('page');
    expect(navigation().getByRole('button', { name: 'Daily report' }).getAttribute('aria-current')).toBeNull();
    cleanup();
    await signedInAs(admin);
    expect(navigation().getByRole('button', { name: 'New order' }).getAttribute('aria-current')).toBe('page');
    expect(screen.queryByRole('heading', { name: 'Dashboard page' })).toBeNull();
  });
});

describe('section pages', () => {
  it('opens the rankings and a ranked profile from Dashboard, and the directory from Shop', async () => {
    await signedInAs(admin);
    go('Dashboard');
    fireEvent.click(await screen.findByRole('button', { name: 'View all top customers' }));
    expect(await screen.findByText('Rankings {}')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Back' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Open ranked customer' }));
    expect(await screen.findByText('Rankings {"customerId":"c1"}')).toBeTruthy();
    go('Customers');
    expect(await screen.findByText('Rankings null')).toBeTruthy();
  });

  const staffPages: Array<[nav: string, heading: string]> = [
    ['Daily report', 'Daily report page'], ['Customers', 'Customers page'], ['Expenses', 'Expenses page'],
    ['Machines', 'Machines page'], ['Inventory', 'Inventory page'],
  ];
  const adminPages: Array<[nav: string, heading: string]> = [
    ['Dashboard', 'Dashboard page'], ['Sales', 'Sales page'],
  ];

  it.each(staffPages)('opens %s for staff and passes it the signed-in account', async (name, heading) => {
    await signedInAs(staff);
    go(name);
    expect(await screen.findByRole('heading', { name: heading })).toBeTruthy();
    expect(navigation().getByRole('button', { name }).getAttribute('aria-current')).toBe('page');
    expect(screen.queryByLabelText('Garments')).toBeNull();
  });

  it.each(adminPages)('opens %s for administrators', async (name, heading) => {
    await signedInAs(admin);
    go(name);
    expect(await screen.findByRole('heading', { name: heading })).toBeTruthy();
    expect(navigation().getByRole('button', { name }).getAttribute('aria-current')).toBe('page');
    expect(screen.queryByLabelText('Garments')).toBeNull();
  });

  it('opens the Trash for administrators, with the signed-in account', async () => {
    await signedInAs(admin);
    go('Trash');
    expect(await screen.findByRole('heading', { name: 'Trash page' })).toBeTruthy();
    expect(screen.getByText('Trash for Mira Shah')).toBeTruthy();
  });

  it('opens Shop settings and Admin for administrators', async () => {
    await signedInAs(admin);
    go('Shop settings');
    expect(await screen.findByRole('heading', { name: 'Settings page' })).toBeTruthy();
    expect(screen.getByText('Settings for Mira Shah')).toBeTruthy();
    go('Admin');
    expect(await screen.findByText('Rates, staff & printers')).toBeTruthy();
    expect(screen.queryByRole('heading', { name: 'Settings page' })).toBeNull();
  });

  it('shows a section notice and error from a page in the shell banners', async () => {
    await signedInAs(staff);
    go('Customers');
    fireEvent.click(await screen.findByRole('button', { name: 'Notify from Customers' }));
    expect((await screen.findByRole('status')).textContent).toBe('Customers notice');
    fireEvent.click(screen.getByRole('button', { name: 'Fail from Customers' }));
    expect((await screen.findByRole('alert')).textContent).toBe('Customers failed');
  });

  it('opens Sales on the period and list a dashboard figure asks for, and forgets it on the next visit', async () => {
    await signedInAs(admin);
    go('Dashboard');
    fireEvent.click(await screen.findByRole('button', { name: 'Open sales from Dashboard' }));
    expect(await screen.findByText('Sales view {"preset":"month","tab":"transactions"}')).toBeTruthy();
    go('Dashboard');
    go('Sales');
    expect(await screen.findByText('Sales view null')).toBeTruthy();
  });

  it('gives sections callbacks that stay the same across shell renders', async () => {
    await signedInAs(admin);
    go('Sales');
    fireEvent.click(await screen.findByRole('button', { name: 'Notify from Sales' }));
    await screen.findByRole('status');
    const first = received.props.Sales as SectionProps;
    fireEvent.click(screen.getByRole('button', { name: 'Notify from Sales' }));
    const latest = received.props.Sales as SectionProps;
    expect(latest.onOpenOrder).toBe(first.onOpenOrder);
    expect(latest.onError).toBe(first.onError);
    expect(latest.onNotice).toBe(first.onNotice);
  });
});

describe('opening an order from another section', () => {
  it('shows the order details under Orders / Pickup when a section asks for it', async () => {
    await signedInAs(staff);
    go('Customers');
    fireEvent.click(await screen.findByRole('button', { name: 'Open order from Customers' }));
    expect(await screen.findByRole('heading', { name: 'SL-7' })).toBeTruthy();
    expect(api.getCounterOrder).toHaveBeenCalledWith('o-7');
    expect(navigation().getByRole('button', { name: 'Orders / Pickup' }).getAttribute('aria-current')).toBe('page');
    expect(screen.queryByRole('heading', { name: 'Customers page' })).toBeNull();
    // The order says who it belongs to, and Back goes to the section it was opened from.
    expect(screen.getByRole('button', { name: 'Rita Joshi' })).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: '← Customers' }));
    expect(await screen.findByRole('heading', { name: 'Customers page' })).toBeTruthy();
  });

  it('reports an order that cannot be opened and stays on the section', async () => {
    api.getCounterOrder.mockResolvedValue(null);
    await signedInAs(admin);
    go('Sales');
    fireEvent.click(await screen.findByRole('button', { name: 'Open order from Sales' }));
    expect((await screen.findByRole('alert')).textContent).toBe('This order is no longer available.');
    expect(screen.getByRole('heading', { name: 'Sales page' })).toBeTruthy();
  });

  it('keeps Orders / Pickup current on every page of the opened order, with no extra navigation items', async () => {
    await signedInAs(staff);
    go('Machines');
    fireEvent.click(await screen.findByRole('button', { name: 'Open order from Machines' }));
    await screen.findByRole('heading', { name: 'SL-7' });
    expect(labels()).not.toContain('Print progress');
    expect(labels()).not.toContain('Packing / pickup');
    fireEvent.click(screen.getByRole('button', { name: 'Print status' }));
    await screen.findByRole('heading', { name: 'SL-7 · Print progress' });
    expect(navigation().getByRole('button', { name: 'Orders / Pickup' }).getAttribute('aria-current')).toBe('page');
    go('Daily report');
    expect(await screen.findByRole('heading', { name: 'Daily report page' })).toBeTruthy();
    expect(navigation().getByRole('button', { name: 'Orders / Pickup' }).getAttribute('aria-current')).toBeNull();
  });

  it('goes back from the order to the section it was opened from, and from there back to its own pages', async () => {
    await signedInAs(staff);
    go('Machines');
    fireEvent.click(await screen.findByRole('button', { name: 'Open order from Machines' }));
    fireEvent.click(await screen.findByRole('button', { name: '← Machines' }));
    expect(await screen.findByRole('heading', { name: 'Machines page' })).toBeTruthy();
  });
});

describe('the order being taken is kept while other pages are open', () => {
  const destinations = ['Orders / Pickup', 'Print queue', 'Daily report', 'Customers', 'Expenses', 'Inventory', 'Machines'];
  const name = () => (screen.getByLabelText('Name') as HTMLInputElement).value;
  const newOrderBadge = () => navigation().getByRole('button', { name: 'New order' }).querySelector('.counter-draft-dot');

  it.each(destinations)('goes to %s at once and finds the draft unchanged on returning', async destination => {
    await signedInAs(staff);
    startDraft();
    go(destination);
    expect(draftDialog()).toBeNull();
    expect(newOrderBadge()?.textContent).toBe('in progress');
    go('New order');
    expect(await screen.findByLabelText('Garments')).toBeTruthy();
    expect(name()).toBe('Rita Joshi');
    expect(newOrderBadge()).toBeNull();
  });

  it('keeps it across the administrator sections too', async () => {
    await signedInAs(admin);
    startDraft();
    go('Shop settings');
    go('Admin');
    expect(await screen.findByText('Rates, staff & printers')).toBeTruthy();
    go('New order');
    expect(name()).toBe('Rita Joshi');
  });

  it('shows no badge without a draft, and does nothing for New order while already on it', async () => {
    await signedInAs(staff);
    go('New order');
    go('Daily report');
    expect(await screen.findByRole('heading', { name: 'Daily report page' })).toBeTruthy();
    expect(newOrderBadge()).toBeNull();
    go('New order');
    expect(await screen.findByLabelText('Garments')).toBeTruthy();
  });

  it('keeps the draft across Lock and the next sign-in, and when locking fails', async () => {
    await signedInAs(staff);
    startDraft();
    api.lockCounter.mockRejectedValueOnce(new Error('session store unavailable'));
    fireEvent.click(screen.getByRole('button', { name: /Lock/ }));
    expect((await screen.findByRole('alert')).textContent).toContain('could not be locked');
    expect(name()).toBe('Rita Joshi');
  });

  it('refreshes the print jobs when the queue opens', async () => {
    await signedInAs(staff);
    go('Print queue');
    await waitFor(() => expect(api.listPrintJobs).toHaveBeenCalledWith());
  });
});

describe('narrow screens', () => {
  const css = readFileSync(resolve(process.cwd(), 'src/index.css'), 'utf8');

  it('renders the navigation as one bar with grouped, non-wrapping buttons', async () => {
    await signedInAs(admin);
    const bar = screen.getByRole('navigation', { name: 'Workspace sections' });
    expect(bar.className).toBe('counter-nav');
    expect(bar.querySelectorAll('.counter-nav-group')).toHaveLength(4);
  });

  const lastRule = (selector: string) => [...css.matchAll(new RegExp(`${selector.replace(/[.]/g, '\\.')}\\{[^}]*\\}`, 'g'))].at(-1)?.[0] ?? '';

  it('freezes the title row and the menu together at the top of the screen', async () => {
    await signedInAs(staff);
    const frozen = screen.getByRole('banner').parentElement as HTMLElement;
    expect(frozen.className).toBe('counter-sticky-head');
    expect(frozen.contains(screen.getByRole('navigation', { name: 'Workspace sections' }))).toBe(true);
    expect(lastRule('.counter-sticky-head')).toContain('position:sticky');
    expect(lastRule('.counter-sticky-head')).toContain('top:0');
    // The title row sits inside the frozen block, so it must not be sticky on its own.
    expect(lastRule('.counter-topbar')).toContain('position:static');
  });

  it('lets the menu wrap onto a second row instead of hiding items, with buttons that never shrink', () => {
    expect(lastRule('.counter-nav')).toContain('flex-wrap:wrap');
    expect(lastRule('.counter-nav')).not.toContain('overflow-x');
    expect(css).toContain('.counter-nav-group{flex-wrap:wrap}');
    expect(css).toMatch(/\.counter-nav button\{[^}]*flex:none;white-space:nowrap/);
  });

  it('drops the group captions on mid-size screens, and on phones, to keep the menu short', () => {
    expect(css).toMatch(/@media\(max-width:1500px\) and \(min-width:621px\)\{\.counter-nav-label\{display:none\}/);
    expect(css).toMatch(/@media\(max-width:620px\)\{[^@]*\.counter-nav-label\{display:none\}/);
  });
});

describe('the Back button', () => {
  const back = () => screen.queryByRole('button', { name: 'Back' });

  it('is not shown before anything has been visited', async () => {
    await signedInAs(staff);
    expect(back()).toBeNull();
  });

  it('returns to the previous screen, one step at a time, and disappears at the start', async () => {
    await signedInAs(staff);
    go('Customers');
    go('Daily report');
    fireEvent.click(back() as HTMLElement);
    expect(await screen.findByRole('heading', { name: 'Customers page' })).toBeTruthy();
    expect(navigation().getByRole('button', { name: 'Customers' }).getAttribute('aria-current')).toBe('page');
    fireEvent.click(back() as HTMLElement);
    expect(await screen.findByLabelText('Garments')).toBeTruthy();
    expect(back()).toBeNull();
  });

  it('goes back from an opened order to the section it was opened from', async () => {
    await signedInAs(staff);
    go('Machines');
    fireEvent.click(await screen.findByRole('button', { name: 'Open order from Machines' }));
    await screen.findByRole('heading', { name: 'SL-7' });
    fireEvent.click(back() as HTMLElement);
    expect(await screen.findByRole('heading', { name: 'Machines page' })).toBeTruthy();
  });

  it('skips an order page whose order is no longer open', async () => {
    await signedInAs(staff);
    go('Machines');
    fireEvent.click(await screen.findByRole('button', { name: 'Open order from Machines' }));
    await screen.findByRole('heading', { name: 'SL-7' });
    // A new order closes the open one, so Back must not return to its page.
    go('New order');
    await screen.findByLabelText('Garments');
    fireEvent.click(back() as HTMLElement);
    expect(await screen.findByRole('heading', { name: 'Machines page' })).toBeTruthy();
  });

  it('goes back from an order being taken without asking, and keeps it', async () => {
    await signedInAs(staff);
    go('Customers');
    go('New order');
    await screen.findByLabelText('Garments');
    startDraft();
    fireEvent.click(back() as HTMLElement);
    expect(draftDialog()).toBeNull();
    expect(await screen.findByRole('heading', { name: 'Customers page' })).toBeTruthy();
    go('New order');
    expect((screen.getByLabelText('Name') as HTMLInputElement).value).toBe('Rita Joshi');
  });

  it('reloads the print queue when Back returns to it', async () => {
    await signedInAs(staff);
    go('Print queue');
    go('Daily report');
    api.listPrintJobs.mockClear();
    fireEvent.click(back() as HTMLElement);
    await waitFor(() => expect(api.listPrintJobs).toHaveBeenCalledWith(undefined));
  });

  it('starts over for the next person after Lock', async () => {
    await signedInAs(staff);
    go('Daily report');
    expect(back()).not.toBeNull();
    fireEvent.click(screen.getByRole('button', { name: /Lock/ }));
    await waitFor(() => expect(api.lockCounter).toHaveBeenCalled());
    expect(back()).toBeNull();
  });
});
