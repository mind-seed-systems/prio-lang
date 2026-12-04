# Catalogue acquisition bindings

Each operator-pinned acquisition definition selects a project, one evidence
source and a freshness window. The trusted worker checks the source-specific
grant before acquisition and at the publication fence. Acquisition returns a
checked [`ObservationBatch`](project-catalogue.md#observations-and-freshness).
The batch contains opaque project and subject keys, state and timestamps.
File paths, producer UIDs and marker values stay in host configuration.

## Binding fields

Host, storage and session acquisitions have `kind`, a stable `project` ID,
`owner_uid` for the approved file producer and `max_age_seconds` between 1
and 86,400. The other fields depend on `kind`. [Git acquisition](project-catalogue.md#acquisition-publication-and-recovery)
uses its own configured binding.

| Kind | Exact grant | Other binding fields |
| --- | --- | --- |
| `host` | `catalogue.host:<host>` | `host`, `identity_file`, `identity` |
| `storage` | `catalogue.storage:<volume>` | `host`, `volume`, `path`, `identity`, optional `require_mount` |
| `session` | `catalogue.session:<session>` | `checkout`, `session`, `path` |

IDs are restricted catalogue keys. In a host or storage definition,
`identity` is a comparison value provisioned by the operator. Example
definitions use synthetic identities and directories.

```json
{
  "kind": "storage",
  "project": "local:survey",
  "host": "beech",
  "volume": "research",
  "path": "/example/storage/research",
  "identity": "synthetic-research-volume",
  "owner_uid": 1000,
  "require_mount": true,
  "max_age_seconds": 300
}
```

The storage root holds an operator-provisioned `.prio-volume-id` regular
file containing the identity with an optional final newline. The host
heartbeat checks the corresponding exact file named by `identity_file`.
Paths are absolute and normalized. The worker opens each component without
following symbolic links. Before reading a regular file it verifies the
opened inode and configured producer UID and refuses group- or world-writable
evidence. Session reports additionally require no permissions for other
users. A replaced or modified file during collection makes the acquisition
unavailable. The adapter opens only these named locations, never enumerates
hosts, storage, sessions or directories, and runs no subprocesses.

## Physical evidence

A local heartbeat reports the host available once the bound identity file
is verified. It proves an observation from the approved local identity
at the capture time. If the worker cannot obtain that evidence, the source
is unavailable. A missing heartbeat does not establish a remote host's
physical state.

A storage acquisition reports the approved volume available after verifying
its identity marker. With `require_mount`, it also requires the root to
cross a mount boundary from its immediate parent in the worker's mount
namespace. A bare mount point with a reachable parent then counts as an
observed unavailable volume. A leaf absent beneath a verified reachable
parent also counts as observed unavailable. An unexpected marker, unsafe
path, inaccessible parent or uncertain identity makes the acquisition
unavailable. One local probe does not establish global storage coverage.

A verified unavailable volume is an observation with `availability` of
`unavailable` and the current `observed_at`. An unavailable acquisition
has batch state `unavailable` and no new observation. Keep last verified
evidence and its timestamp when recording the latter. Project lifecycle is
an independently authored declaration.

## Session evidence

The approved runtime writes one bounded JSON report for the exact checkout
and session in the binding. Use an atomic replacement of the report file
with the configured ownership and permissions. A report names the source
observation time as Unix seconds and can include one opaque task key.

```json
{
  "version": "catalogue-session-report/1",
  "project": "local:survey",
  "checkout": "beech-review",
  "session": "survey-17",
  "observed_at": 1796004100,
  "state": "active",
  "task": "survey-7"
}
```

The adapter admits only these fields. Version, project, checkout and session
must match the binding, and the source timestamp cannot be later than the
trusted acquisition clock. The states are `active`, `paused`, `completed`,
`failed` and `unknown`. A current read preserves the producer's timestamp.
The batch's `checked_at` records the acquisition time and `expires_at`
comes from the original observation and the binding's freshness window.
Rereading an old report cannot renew it. A report that arrives with an
older observation time preserves the latest known session claim and marks
the acquisition unavailable. A missing, oversized, malformed or unverified
report also yields an unavailable acquisition. Adopting a runtime
producer requires its own authority to generate the report for the binding.

File probes have a byte budget and check their worker time budget before
publication. Run them on approved local filesystems. Storage whose kernel
operations can block needs its own mount-level timeout and recovery policy.
