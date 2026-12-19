# Changelog

## [Unreleased]

## [0.11.0] - 2026-12-19

### Added

- Collect all garments or choose quantities from individual bill lines. In-progress pickups show how many garments have been collected.
- Open Top customers from the Dashboard to rank customers by actual spending or order count, or filter to repeat customers. Rankings can cover this month, the last three months, this year, or all time.
- Choose Cash, UPI, or Cash + UPI directly on the saved bill. Record a payment without collecting anything, or choose No payment today for a partial pickup.

### Fixed

- Exclude cancelled and trashed orders and refunded payments from customer rankings.
- Match older bills on shared phone numbers when the customer name differs in case or spacing.
- Reuse the original payment request when a cashier retries an interrupted pickup or payment.

## [0.10.0] - 2026-12-05

### Added

- The new-order screen has a **Print customer bill** checkbox that starts checked. If you skip printing, you can still preview and print the saved bill later.
- Choose whether to print tags for each garment and service line. Iron starts with tags off. Other services start with tags on. You can change the choice for each line.
- Browse the full customer list a page at a time. Sort by total billed or number of orders. Filter to repeat customers with at least two non-cancelled orders outside the trash.

### Changed

- The app upgrades the local database from schema version 11 to 12 on first launch.

[Unreleased]: https://github.com/QueryPlanner/smart-laundry-pos/compare/v0.11.0...HEAD
[0.11.0]: https://github.com/QueryPlanner/smart-laundry-pos/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/QueryPlanner/smart-laundry-pos/compare/v0.9.0...v0.10.0
