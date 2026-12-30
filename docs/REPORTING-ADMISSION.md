# Reporting during explicit admission

The explicit admission interview reconciles standard Zigbee reporting before
publishing its completed evidence. Normal startup and observational device probes
do not bind devices or change reporting configuration.

Plans reuse the shared measurement, equipment and HVAC definitions, together with
the bridge's standard lighting, covering and metering attributes. A fresh Active
Endpoints response and matching Simple Descriptor identify the physical endpoint
and server cluster. Missing candidate values are read in small pages. Only an
unambiguous answer with the expected wire type can enter a reporting plan;
reported access flags must also permit reporting when present. Refused, omitted,
wrong-type and already-attempted reads are not retried by the setup pass.

For each eligible cluster, setup binds that endpoint to the coordinator's
registered client endpoint and requires a successful Bind response. It then reads
the reporting configuration. Valid existing intervals and reportable-change
values are preserved. Only a `NOT_FOUND` entry or explicitly disabled reporting
is configured, and a successful write is followed by readback. These defaults
(zero or five seconds minimum, one hour maximum, type-specific change) are local
policy, not standards-mandated intervals. Unsupported or ambiguous configuration
responses are left unchanged. Disabled or inconsistent readback is not recorded
as confirmed reporting.

Before reporting, setup binds every standard command output on the endpoint
(On/Off, Level Control, Scenes and Color Control client clusters) to the
coordinator's endpoint 1, after any reviewed button binding. Switches, remotes
and sensors such as the IKEA TRÅDFRI motion sensor signal input with these
commands. Without a binding they send them wherever their own table points,
often a group the coordinator is not in, so the input never arrives. Adoption
does not add bindings. To repair an adopted device whose reports never arrive,
use `--config bind` while the bridge runs, or `--zigbee-admin` `bind` for its
command outputs.

The first unanswered setup transaction stops the whole pass; an unanswered final
interview transaction defers setup entirely. This avoids walking the remaining
clusters of a device that has gone to sleep. The completed interview records the
deferral instead of claiming successful configuration. There is no automatic
background retry or forced wake-up. A subsequent explicit admission can reconcile
again without replacing a valid configuration.

Setup uses the same cancellable destination receipt and adapter session as the
interview. Membership changes cancel it rather than sending further requests to
the previous short address. Link-key completion callbacks continue to be serviced
during reporting waits. `Finished` is written only after key cleanup and final
receipt validation, with binding statuses and confirmed configuration readbacks
retained in that interview for inventory inspection.

IAS enrollment and reviewed Tuya commissioning remain their own protocols. This
pass does not invent reporting attributes for proprietary datapoints or publish
new Matter endpoints. The tests include a complete ASH/EZSP pseudo-terminal
admission with key completion interleaved into reporting, plus cooperative,
refusing, sleeping, ambiguous-response and rejoining device behaviours. Physical
report delivery after admission still needs qualification with the actual device.
