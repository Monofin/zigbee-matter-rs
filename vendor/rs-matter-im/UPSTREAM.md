# Pinned upstream adaptation

Source: https://github.com/project-chip/rs-matter/tree/caeeff5835ed31af12b36da3146ac55c751535c8/rs-matter-im

License: Apache-2.0; original headers and LICENSE retained.

Changes: standalone manifest expanded from upstream workspace metadata; other
rs-matter packages remain pinned to that same revision. This is a local package
override, not a claim of an upstream release.

## Exact changed-attribute tracking

Upstream records which attributes changed since each subscriber's last report
in a 16-entry table. When it is full, entries are coarsened to
`(endpoint, cluster, *)`, then `(endpoint, *, *)`, and when more than 16
endpoints have changes pending, to a single global wildcard. On the house bridge
(about 150 endpoints, meters reporting every second) that happened within
seconds, so every report to Home Assistant's wildcard subscription was the whole
data model: a passive capture on 2026-12-08 showed reports of about 215 KB, each
taking 4 to 5 s of chunked round trips, with the reporter busy about 70% of the
time. Changes made during one dump overflowed the table again. A motion change
waited behind the dump in flight: 1 to 2 s from sensor to light.

`ChangedAttrs` is now a map from each changed path to its latest change ID, so
a report carries exactly the paths that changed and nothing is ever coarsened.
It holds at most one entry per attribute of the node, and entries go once every
subscriber has reported them (`purge_up_to`, unchanged). Wildcards are recorded
only when the change itself is one (an endpoint or cluster added or removed, or
everything dirtied at once): as upstream, a recorded wildcard absorbs the
entries it covers and takes the IDs of later changes under it. A change is
looked up by its path and its four coarser keys, so the cost no longer grows
with the number of changes. `MAX_CHANGED_ATTRS` and the promotion code and
tests are gone. The map needs `alloc`, which the bridge's `std` build has.

Each entry also keeps when it was recorded, so the reporter can log how long
the oldest change in a report waited (see Latency log below).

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

## Latency log

With the `log` feature, each report that carries attribute changes logs at
info level on the `latency` target: the subscriber, how long its oldest change
waited for a reporter, and how long the report took until the subscriber
acknowledged its last chunk. Nothing is logged unless that target is enabled
(`RUST_LOG=latency=info`).

The standalone Cargo.lock pins the dependency graph used by the separately run
unit tests in CI. The application uses its root Cargo.lock.
