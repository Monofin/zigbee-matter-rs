# Automatic IAS enrollment

Status: implemented for standard auto-enroll-request sensors, with deterministic coordinator and serial-PTY qualification. No household pairing or physical IAS sensor test was performed. External heating-controller integration remains outside this work.

The session dispatcher runs before interview correlation and runtime application filtering. It persists zone-ID reservations before any success response, checks CIE ownership, handles early requests without prematurely denying a new sensor, and verifies the sensor's enrolled state. IDs survive restart, reset and address changes. An enrolled state does not survive a membership change without new evidence.

`Store::ias()` returns a shared serialized ledger writer retaining the directory lock. Call it before moving the store into `Startup`; after verifying the active network, `Ezsp::enable_ias(store, network)` checks the actual adapter EUI64 and ledger scope. `ias_state(ieee, endpoint)` reports Unverified, AwaitingConfirmation or Confirmed. The durable file contains allocations and network/CIE identity, never a cached claim that a sensor is currently enrolled.

A known sensor's reset can clear CIE to zero. After a current-membership typed read proves the matching zone type, un-enrolled state and zero CIE, the service writes its CIE once. It reads that value back before responding to the original request. An Enroll Request arriving before the write acknowledgement advances reconciliation; it does not repeat the write. A foreign nonzero CIE is never overwritten. Missing verification remains uncertain, then expires; expiry sends nothing.

## Implemented integration seams

- `interview.rs::interview` reads the IAS probe attributes and requests enrollment only for a verified admitted device that advertises an IAS Zone server, after reading its typed ZoneType.
- The common `services.rs` hook runs before `Target::exchange` correlation, including requests arriving before a CIE write response. `Wire` retains commissioning-key cleanup independently.
- `device_reports::next_or` is used both by idle runtime and controls waiting for a reply. The normalized callback hook serves enrollment before its interested filter, with verified physical attribution.
- `ash::Ezsp` owns the serial session and its destination incarnations. Ordinary EZSP commands can queue callbacks while waiting for a command reply. Run protocol services after that command completes; do not recursively issue a command from the ASH frame parser.
- The enrollment store shares the original lock through an owned lease and one mutex-protected ledger state. Crash-safe replacement synchronizes file and parent directory. A failed durability barrier prevents later writes until reopening.

One common session dispatcher serves both interview and runtime. It classifies lifecycle callbacks first, serves peer-initiated protocol requests second, and delivers remaining messages to the active correlated transaction and application report consumer. Requests received during EZSP command waits stay queued until the serial transaction has completed. There remains one owner and one command in flight on the serial link.

## Durable identity and transaction contract

1. Verify local coordinator EUI64 through the adapter. Scope the ledger to that CIE and the network instance. A changed coordinator/network instance requires explicit reconciliation; an old ledger must never silently enroll devices into another network.
2. Key a zone by device EUI64 plus physical endpoint. Allocate a unique ZoneID in `0..=254`; `255` is invalid. Persist allocation before sending any success response. Capacity exhaustion is an explicit enrollment refusal, not truncation or ID reuse.
3. Persist allocation separately from current enrollment evidence. Historical `enrolled=true` is not current evidence after startup, a confirmed new admission, or a reset. A short address is never the durable key.
4. Read typed ZoneState, ZoneType, IAS_CIE_Address and ZoneID. Respect another nonzero CIE address unless migration/ownership replacement was explicitly requested. Preserve the stable local allocation across an ordinary rejoin.
5. Register the bounded pending enrollment operation before writing `IAS_CIE_Address` (`0x0010`, IEEE-address type). Otherwise an immediate Zone Enroll Request can beat the write response.
6. Accept a standard server-to-client Zone Enroll Request (cluster `0x0500`, command `0x01`) only from the verified device/endpoint and current membership, with the expected zone type. Return client-to-server Zone Enroll Response (`0x00`), echoing the request TSN and using the persisted ZoneID. Duplicate requests receive the same ID. An unrelated request cannot complete another device's operation.
7. Read ZoneState and ZoneID back. Record completion only after the device confirms enrollment and the assigned ID; a successful adapter send or default response is insufficient. A lost response means uncertain outcome followed by reconciliation, not optimistic success.
8. A timeout ends the pending transaction and releases its waiter. It does not erase a durable ID reservation or claim the sensor is unenrolled: the device may have accepted the response. Later requests can be reconciled against the reservation. A finite retry budget must not become a periodic arming/configuration loop.

The service must be able to answer a known device's valid repeat enrollment request without reopening network pairing. Admission authorization and IAS enrollment are different operations. Unknown peers do not gain membership or a zone merely by sending a request.

## Shutdown and recovery

The session owns pending enrollments and their cancellation. Stop admitting new enrollment work first, retire membership-scoped work, complete/cancel protocol waiters, then close the serial session and release the durable store. No spawned sleep may later send a response through a successor session.

A membership change or conflicting address invalidates in-flight work, while the ledger keeps its stable device identity and ID. A successor session re-reads CIE/ZoneState/ZoneID before treating the device as enrolled. Physical reset can clear those attributes; reconcile it as a new operation on the same stable allocation. Device removal needs an explicit retirement policy; never immediately recycle an ID while delayed notifications from its former owner may still arrive.

Persist only state transitions that matter for recovery. Ordinary notifications and timeout ticks do not require rewriting the ledger. Use the existing crash-safe write discipline, with corruption failing closed instead of creating an empty allocation table.

## Acceptance criteria and qualification

The following remains the broader acceptance checklist; the concrete tests completed in this change are listed separately below:

- Enroll Request before the CIE write response, during another device's read, and during an EZSP send acknowledgement wait; each gets its response without losing the original transaction.
- Typed ZoneType, CIE and ZoneID reads; wrong endpoint, direction, manufacturer header, TSN, sender or membership cannot complete enrollment.
- Two peers enroll concurrently; duplicate/retried requests retain their distinct IDs. All 255 IDs exhaust cleanly without wrapping.
- Crash after allocation, after CIE write and after response send; reopen/reconcile without a second ID or false completion.
- Lost write response, lost response acknowledgement and missing final readback; each leaves an explicit uncertain/pending result with no invented enrolled state.
- Shutdown at every await; no callback or timer can send after session retirement, and the serial port and ledger lock are released.
- Reset/rejoin with a changed short address; stable ID remains, stale short-address callbacks are rejected, and enrollment is verified again.
- Foreign CIE ownership, wrong network ledger, corrupted ledger and deliberate removal/re-enrollment.
- Actual IAS notification travels through both Matter fabrics after enrollment, with no fabricated contact/alarm/tamper/battery state. Pairing remains closed throughout the post-enrollment tests.

Physical confirmation requires a spare IAS sensor. Until then, protocol-fixture results must remain clearly distinguished from hardware qualification.

## Completed verification

Coordinator unit and Linux serial-PTY tests cover:

- unique durable allocation, duplicate reservation, all 255 IDs exhausted without wrapping, compatible adoption of an existing ID, conflicting IDs, wrong network/CIE scope, corrupt storage, reopening and lock lifetime;
- preparation before CIE write, foreign ownership refusal, one write after a missing ZCL write reply, and typed readback before a confirmed interview observation;
- early Enroll Request held until descriptor/ownership preparation, request during another EZSP command wait, duplicate requests with the same ID, and a peer request TSN equal to the service read TSN;
- rejoin invalidation and foreign-CIE verification before any success response; a duplicate request cannot bypass an outstanding ownership probe;
- known-zone reset/CIE-zero recovery, Enroll Request before adapter acknowledgement, missing ZCL write acknowledgement, successful readback, and missing readback remaining uncertain;
- deadline cleanup without recycling reservations or issuing timer-driven writes; original membership retirement clears pending authority;
- cancellation during the service's serial send retires the session and releases the port/store when the controller shuts down.

The tests use EZSP 13 on a PTY, not radio hardware. Existing EZSP 19 normalization tests still run, but a complete IAS enrollment on an EZSP 19 hardware adapter remains unqualified. The independent Matter qualification covers contact/leak notifications; it does not simulate a physical sensor's firmware pairing behavior.

## Remaining boundaries

- Sensors using auto-enroll-response without sending an Enroll Request, and manual/button enrollment variants, are not silently declared supported. Their enrollment method needs explicit evidence and its own qualification.
- Pending and early requests expire, but a timeout never sends an enrollment response or retries a write. A sleeping sensor may need a later genuine request or a new explicit interview.
- The ledger does not recycle IDs automatically. Administrative retirement/migration must verify ownership before making an ID reusable.
- Crash injection at every persistence barrier, interleaved multi-peer physical enrollment and a real IAS sensor remain additional qualification work.

Protocol references: [NXP auto-enroll-request procedure](https://mcuxpresso.nxp.com/mcuxsdk/25.12.00/html/middleware/wireless/zigbee/Docs/JNUG3132/IAS_Zone_cluster/topics/auto-enroll-request.html) and [Silicon Labs IAS Zone client](https://docs.silabs.com/zigbee/8.2.3/zigbee-af-api/ias-zone-client). The host cleanup bounds are operational limits, not standard-mandated delays.

Outstanding IAS reads and writes own their wire transaction tuple until response, timeout, membership retirement or session shutdown. An RAII reservation prevents the ordinary sequence allocator or another sender from reusing the TSN while the service still accepts its reply; retirement then starts the existing late-reply guard. The deterministic allocator regression advances past both the former 16-second reservation and IAS verification deadline without sleeping, and checks active ownership, pruning, reassignment and release.
