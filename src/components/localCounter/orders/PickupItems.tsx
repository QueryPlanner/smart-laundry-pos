import { Button } from '@/components/ui/button';
import type { CounterSavedOrder } from '@/lib/localFirst/counter';
import { chosenQuantity, remaining, type PickupMode, type PickupQuantities } from '@/lib/localFirst/orders/pickup';
import { money } from '../ui';

const MODES: ReadonlyArray<{ mode: PickupMode; label: string }> = [
  { mode: 'all', label: 'Collect all' },
  { mode: 'some', label: 'Collect some' },
  { mode: 'payment', label: 'Payment only' },
];

interface PickupItemsProps {
  order: Pick<CounterSavedOrder, 'lines'>;
  open: boolean;
  working: boolean;
  pickup: {
    mode: PickupMode;
    setMode(mode: PickupMode): void;
    quantities: PickupQuantities;
    setQuantity(itemId: string, quantity: number): void;
    going: number;
    left: number;
  };
}

export const PickupItems = ({ order, open, working, pickup }: PickupItemsProps) => {
  const collecting = open && pickup.mode !== 'payment';
  return (
    <section className="counter-pickup-items" aria-label="Garment pickup">
      {open && (
        <div className="counter-pickup-modes" role="group" aria-label="Pickup action">
          {MODES.map(({ mode, label }) => (
            <Button
              key={mode}
              className="counter-touch"
              variant={pickup.mode === mode ? 'default' : 'outline'}
              aria-pressed={pickup.mode === mode}
              disabled={working}
              onClick={() => pickup.setMode(mode)}
            >
              {label}
            </Button>
          ))}
        </div>
      )}
      <div className="counter-pickup-table-wrap">
        <table className="counter-pickup-table" aria-label="Garments">
          <thead>
            <tr>
              <th scope="col">Garment</th>
              <th scope="col">Ordered</th>
              <th scope="col">Already collected</th>
              {collecting && <th scope="col">Collect now</th>}
              <th scope="col">Remaining</th>
            </tr>
          </thead>
          <tbody>
            {order.lines.map(line => {
              const available = remaining(line);
              const quantity = collecting ? chosenQuantity(line, pickup.quantities) : 0;
              const name = `${line.garment} · ${line.service}`;
              return (
                <tr key={line.itemId}>
                  <th scope="row">{name}<small>{money(line.lineTotalMinor)}</small></th>
                  <td>{line.quantity}</td>
                  <td>{line.handedOverCount}</td>
                  {collecting && (
                    <td>
                      {pickup.mode === 'some' && available > 0 ? (
                        <div className="counter-pickup-stepper">
                          <Button
                            variant="outline"
                            className="counter-touch"
                            aria-label={`Collect one fewer ${name}`}
                            disabled={working || quantity === 0}
                            onClick={() => pickup.setQuantity(line.itemId, quantity - 1)}
                          >−</Button>
                          <span>{quantity}</span>
                          <Button
                            variant="outline"
                            className="counter-touch"
                            aria-label={`Collect one more ${name}`}
                            disabled={working || quantity === available}
                            onClick={() => pickup.setQuantity(line.itemId, quantity + 1)}
                          >+</Button>
                        </div>
                      ) : quantity}
                    </td>
                  )}
                  <td>{available - quantity}</td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
      {collecting && (
        <p className="counter-pickup-selection" role="status">
          {`${pickup.going} ${pickup.going === 1 ? 'garment' : 'garments'} being collected · ${pickup.left} remaining`}
        </p>
      )}
    </section>
  );
};
