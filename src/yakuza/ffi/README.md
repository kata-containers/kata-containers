# The Phase 16 foreign-function layer

The system calls Rattle lacks, behind one audited layer
(`.planning/phase-16-plan.md`). Three parts, and only three (§1.3):

| Part | Where | What it is |
|---|---|---|
| FFI-PROVED | `ffi/` (this folder's crate) | Proved Rattle: argument marshalling, result and error decoding, the handle state machine. Correctness lives here and is proved like the verdict core. |
| FFI-SHIM | `ffi_shim/` | The listed foreign calls themselves: declarations with their contracts (the axioms a verdict lists) plus the smallest C that can perform them. No decisions, no retries, no policy. |
| FFI-LIST | `ffi_shim/FFI-LIST.txt` | The inventory as data: one entry per foreign call, with its contract and test references. CI (`toolchain/check-ffi-list.sh`) requires the list, the declarations and the built verdict's `.axioms` to name the same set. |

Two programs exercise the layer in CI: `ffi_probe/` (proved; carries
the axioms and runs the host-independent cases) and `ffi_selftest/`
(unproved, the `verdictd` shell shape; runs the real foreign side end
to end — spawn/wait, confinement, mappings, KVM where a device opens,
SCM_RIGHTS fd passing). `ffi_false_contract/` is the deliberately
false contract whose build must fail (tagged `manual`;
`toolchain/test-ffi-false-contract.sh` is the leg).

The boundary rules (§2) bind every call: totality (no abort crosses),
the lossless integer error model (raw errno in a `u32`, decoded
exhaustively by `ffi::decode_errno`, unnamed values carried as
`Unknown(raw)`), ownership (each side frees only what it allocated;
handles are owned values closed exactly once), and a one-way boundary
(no callbacks into proved code).

Boundary version: not yet frozen. Unit 16-06 freezes v1 with the
FFI-LIST hash once parity (16-05, gated on a real baseline) has run.
