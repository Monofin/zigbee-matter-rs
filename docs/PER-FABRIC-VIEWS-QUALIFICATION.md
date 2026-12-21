# Per-fabric views: two-fabric bench qualification

How to check `--devices hide-from` / `show-to` (see
[INVENTORY.md](INVENTORY.md#hiding-a-device-from-one-controller)) on a bench
bridge commissioned into two fabrics, including the ways it can fail. Run it
on a bench only: never against a production state directory, and never with a
controller that a household uses.

## What can go wrong, and what the bridge does

The node is given every fabric's view at once (`views.rs` `apply`). For the
fabric an operator names, the request can end four ways:

| Condition | How it is reached | Bridge answer | Checked by |
|---|---|---|---|
| The node takes the view | normal | `Hid {..} from fabric ..` and the table; `hidden.json` keeps the change | unit `a_view_the_node_takes_is_kept`, bench step 3 |
| The node refuses it (`HideError::Io`: its state could not be saved) | the node's state directory (`fabrics/weft`) is full, read-only or not writable | fails: `the node refused fabric .. its view: saving the node's state: ..`; `hidden.json` and the node's views put back | unit `a_view_the_node_refuses_..`, bench step 6 |
| The fabric leaves first | a controller removes its fabric between the operator naming it and the serving loop applying the views | fails: `fabric .. left the bridge before it was given its view`; both put back | unit `a_fabric_that_left_..` (a race, not reproducible on demand) |
| The server stops | `hide-from` while the bridge shuts down or the serving loop fails | fails at once: `the Matter server has stopped`; both put back | units `a_stopped_server_..` and `a_wait_ends_when_the_serving_loop_ends` |

`HideError::NoFabric` and `HideError::RootEndpoint` cannot be reached from
the bridge: the Fabric Index comes from the node's own table in the same call,
and bridged endpoints never get address 0. They would be reported the same
way as `Io`.

A view refused outside an operator request (at start, after an inventory
change, when a fabric is commissioned) is logged and shown by `--devices list`
as `NOT APPLIED: the node refused it: ..`.

Before this check existed, every one of these ended in `Hid ..` and the table:
the operator was told a device was hidden when the node had refused, and the
stopped-server case waited for ever holding the visibility lock.

## Bench

- A bench state directory copied fresh for the run (Garrus:
  `~/.local/share/zigbee-matter/weft-bench`, or a new copy of it). Not
  Daniels' `instance/`.
- The bridge image built from the commit under test, run as a non-root user
  (`docker run --user $(id -u):$(id -g)`): step 6 relies on file permissions,
  which root ignores.
- Two controllers on two fabrics, A and B, each with its own admin state, for
  example the chip-python controller in `~/zmr-hw-test-ctrl` (fabric A) and a
  second chip-python fabric as in `applesim.py` (fabric B).
- At least two bridged endpoints, here written `E1` and `E2`.

## Procedure

1. **Identities before.** Start the bridge. From its log, record the `Matter
   endpoints (bridge -> node)` line. From each controller, read the
   Descriptor PartsList of endpoint 0 and the aggregator, and the Bridged
   Device Basic Information `UniqueID` and `SerialNumber` of `E1` and `E2`.
   Keep a copy of `hidden.json` (if any) and `sha256sum` of it.
2. **Two fabrics.** `zigbee-matter --devices list STATE_DIR`: both fabrics
   are listed with index, Compressed Fabric Identifier, vendor, bridge node
   ID and `nothing hidden`, and no `NOT APPLIED`.
3. **Hide from A only.** `--devices hide-from <CFID of A> E1 STATE_DIR`.
   Expect `Hid {E1} from fabric <A>` and the table with `hidden {E1}` on A.
   On A: E1's node endpoint is gone from the PartsLists, and a read of it
   answers UNSUPPORTED_ENDPOINT; the root ConfigurationVersion has gone up by
   one. On B: E1 is still listed and reads normally; its `UniqueID` is
   unchanged. `hidden.json` has `hidden_from` with A's identifier and `[E1]`.
4. **Restart.** Restart the bridge. `--devices list` shows the same view on
   A; repeat the reads of step 3 with the same results. The bridge to node
   endpoint line is identical to step 1.
5. **Show again by index.** `--devices show-to <index of A> E1 STATE_DIR`.
   A sees E1 again at the same node endpoint, with the same `UniqueID` and
   `SerialNumber` as in step 1. `hidden.json` is back to its step 1 content
   (or gone, if there was none).
6. **Refused view.** Make the node's state directory unwritable:
   `chmod a-w STATE_DIR/fabrics/weft` (the bridge's own `hidden.json` in
   `STATE_DIR` stays writable). Run `--devices hide-from <A> E2 STATE_DIR`.
   Expect a failure naming `the node refused fabric <A> its view: saving the
   node's state:` and `hidden.json and the node's views are unchanged`. Then:
   `sha256sum` of `hidden.json` equals the one before the command; on A, E2
   is still listed and reads normally; `--devices list` shows A with nothing
   new hidden. `chmod u+w STATE_DIR/fabrics/weft` and run the same command
   again: it now succeeds as in step 3. Show E2 again.
7. **A fabric that is gone.** From controller B, remove its own fabric
   (OperationalCredentials RemoveFabric for B's index). `--devices hide-from
   <CFID of B> E1 STATE_DIR` fails with `the bridge has no such fabric`, and
   `hidden.json` is unchanged.
8. **Identities after.** Repeat the reads of step 1 from A. Endpoint
   numbers, `UniqueID` and `SerialNumber` all match.
9. **Clean up.** Stop the bridge; delete the bench state copy or restore it
   from the copy made before step 1.

The run passes when every expectation above holds. Record the commit, the
log lines of steps 3 and 6, and the step 1 and step 8 reads with the result.
