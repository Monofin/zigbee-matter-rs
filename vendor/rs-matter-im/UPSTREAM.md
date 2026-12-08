# Pinned upstream adaptation

Source: https://github.com/project-chip/rs-matter/tree/caeeff5835ed31af12b36da3146ac55c751535c8/rs-matter-im

License: Apache-2.0; original headers and LICENSE retained.

Changes: standalone manifest expanded from upstream workspace metadata; other
rs-matter packages remain pinned to that same revision. This is a local package
override, not a claim of an upstream release.

## Changed-attribute table sized for a bridge

`MAX_CHANGED_ATTRS` is 256 instead of upstream's 16. The table records which
attributes changed since each subscriber's last report. When it is full,
entries are coarsened to `(endpoint, cluster, *)`, then `(endpoint, *, *)`, and
when more than 16 endpoints have changes pending, to a single global wildcard.
On the house bridge (about 150 endpoints, meters reporting every second) that
happened within seconds, so every report to Home Assistant's wildcard
subscription was the whole data model: a passive capture on 2026-12-08 showed
reports of about 215 KB, each taking 4 to 5 s of chunked round trips, with the
reporter busy about 70% of the time. Changes made during one dump overflowed the
table again. A motion change waited behind the dump in flight: 1 to 2 s from
sensor to light.

With one entry per endpoint, a full table degrades to endpoint-level wildcards
(a few hundred bytes per endpoint) instead of a full dump. The bridge serves
fewer than 256 endpoints. The three upstream promotion tests pad the table so
they still exercise 16-entry promotions; a new test records changes on 255
endpoints and checks that no endpoint wildcard appears.

## Concurrent subscription reporters

Upstream sends every subscription report from one loop, one subscriber after
another, and waits for each subscriber's StatusResponse (or for MRP to give up)
before starting the next. Upstream carries this as a TODO in
`process_subscriptions`. A slow or unreachable subscriber therefore delays the
reports to every other subscriber: on the bench, one subscriber that had gone
away held a toggle's report to a healthy controller back by 10 to 17 seconds,
which in the house adds to the motion delay described above.

`process_subscriptions` now runs a coordinator and `REPORTERS` (8) reporters:

- The coordinator keeps upstream's wake rules (next deadline, change, removal,
  torn-down session), drops expired subscriptions, purges reported changes and
  wakes the reporters. A completed report also wakes it.
- `Subscriptions::report` already moves the subscription it hands out into its
  `ReportContext`, so reporters cannot take the same one. The single in-flight
  slot (`reporting`) became one slot per report in flight, so `remove` and
  `clear` still cancel each of them.
- At most one report is in flight per subscriber `(fabric, node)`: the reports
  to one subscriber keep their order, and concurrent reports never race to set
  up two CASE sessions to the same peer. `next_report_at` skips a subscriber
  while its report is in flight, so the coordinator does not spin.
- An Intermittently Connected Device keeps upstream's behaviour: one reporter,
  in passes with one `now` (`report_all`).

There are no new timers; retries keep upstream's back-off. Each report in
flight holds one IM buffer, so the bridge enables `max-im-buffers-64` on
`rs-matter-stack` (16 responders x 2 + 8 reporters fit). Without a free buffer a
report fails and is retried with the subscription's back-off, as upstream.

The standalone Cargo.lock pins the dependency graph used by the separately run
unit tests in CI. The application uses its root Cargo.lock.
