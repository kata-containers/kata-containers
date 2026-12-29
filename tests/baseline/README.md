# Phase 2 baseline suite — FND-04 / FND-05

The yardstick for the whole v5.0 rewrite. **RW-01**: each replaced
component (Phases 17–21) passes this suite before the Rust component it
replaces is removed. The suite records the behaviour of **unmodified
Kata Containers 4.5.0** (the version this repository's `VERSION` file
pins) running a container inside a KVM guest on the build host.

## Freeze rule

This suite is frozen under version control **before** its first
recorded guest run. Any change to this directory after that run
re-opens every parity claim made against the earlier version; the
change, its reason, and the re-run it triggers belong in
`.planning/STATE.md`.

## Running it

On the build host, after the owner's D-C root setup has registered the
`kata` runtime (see the programme's DC-SWITCH.md):

```sh
# One full lifecycle pass (FND-04 evidence):
tests/baseline/baseline_suite.sh

# The FND-05 record: three consecutive passes.
tests/baseline/baseline_suite.sh --passes 3
```

Anywhere, including CI (no KVM, no Kata, no guest):

```sh
tests/baseline/baseline_suite.sh --dry-run
```

The dry run validates the suite's own structure — the digest-pinned
image, the fixed timeouts, the step table — and reports what host
state it can see. CI runs exactly this mode, so the suite's structure
is exercised on every pull request without disturbing the existing
jobs.

## What a pass records

Per pass, in order (output is TAP-shaped, one line per step):

1. Pull the pinned workload image
   (`docker.io/library/alpine:3.22.1@sha256:4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1`).
   This is the suite's only network step.
2. **Create** a container under the `kata` runtime.
3. Refusal: exec into a created-but-not-started container.
4. Refusal: create with a duplicate name.
5. **Start** the container (the guest boots).
6. **Guest proof (FND-04)**: `uname -r` inside the container returns
   the Kata guest kernel, which must differ from the host kernel.
7. **Exec** a command in the guest and match its exact output.
8. Refusal: delete of a running container without force.
9. Refusal: run with an unregistered runtime name.
10. Guest-agent policy points (below).
11. **Stop** the container inside the fixed stop timeout.
12. Refusal: exec into a stopped container.
13. **Delete** the container and verify it is gone.

Determinism: the image is pinned by digest, the workload command is
`sleep 300`, the container name is fixed, and every step runs under a
fixed timeout (pull 600 s, step 120 s, stop 30 s). Nothing else in the
suite touches the network.

## Policy-refusal points

The record names three policy behaviours that replacements must match.
On the unmodified baseline the first is a **recorded expectation** —
the stock Kata agent carries no Yakuza policy gate — and the suite
reports it as such (a SKIP line) rather than claiming a refusal it did
not observe:

- The guest agent refuses a policy change requested from inside the
  workload (`SetPolicy` is always refused by the gated agent,
  Phases 6/18). With `BASELINE_POLICY_PROBES=require` the suite probes
  for it and fails if it cannot; require mode needs a gated guest
  workload image that carries the probe tool, supplied via
  `BASELINE_IMAGE` (the pinned stock image has none, by design).
- A sandbox without a deploy admission does not start, and a revoked
  sandbox stops (Phase 10, plans 10-03/10-04). These need the Yakuza
  gated guest image and are evidenced with Phase 2's host in W3-exec;
  they are not part of the stock-baseline cycle above.
- Every host-to-agent request type is denied without a matching rule
  (Phase 6 criterion 1) — evidenced by the agent-gate CI job, re-run
  against the baseline guest in W3-exec.

## Environment

| Variable | Default | Meaning |
|---|---|---|
| `BASELINE_RUNTIME` | `kata` | Runtime name the D-C switch registers |
| `BASELINE_IMAGE` | pinned digest above | Workload image (digest required) |
| `BASELINE_POLICY_PROBES` | `record` | `require` turns policy points into hard probes |
