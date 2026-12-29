# Phase 16 plan: Foreign-function layer and parity harness

Status: plan only (W4 plan-first, 2026-12-30). No FFI code and no harness code
exist yet; this plan is the phase's first unit. It is written against the tree
as it stands on main at `2d1c36ca`, the pinned Rattle release
(`src/yakuza/toolchain/RATTLE_COMMIT` =
`3237c1496bb7566637d2bacf51c67d8c984d4e56`, the HEAD of the local rattle repo),
and the Phase 2 baseline work in flight in W3. Where this plan names a fact
about the tree or the toolchain, the artefact it came from is named with it.

Phase 16 in ROADMAP.md: **Goal** — the system calls Rattle lacks are available
behind one audited layer. **Requirements** — RTL-03, RW-01. **Success
criterion** — process start, mmap and KVM ioctls work from Rattle and are
tested. **Depends on** — Phases 2 and 3. Phase 3 is landed in CI; Phase 2 is
owner-gated on D-C, and §5 draws that gate inside this phase rather than in
front of it: units 16-01 to 16-04 do not need the baseline, unit 16-05 does.

## 1. What the layer must cross: the FFI inventory

The inventory is derived from the upstream components Phases 17-20 will
replace, as they exist in this tree, and from what the pinned Rattle standard
library already provides natively (§7). Every interface is classified:

- **NATIVE** — Rattle's `os::linux` / `std` already provides it with a
  contract; no foreign call is added for it.
- **FFI** — Rattle lacks it; it may cross only through this layer, as one
  listed foreign call with a stated contract (RTL-03).

### 1.1 Already native (no FFI)

From `library/std/src/os/linux.rt` in the pinned release (~289 functions):
file I/O (`openat`, `read`, `write`, `pread64`/`pwrite64`, `close`, `dup`,
`fcntl` variants, `lseek`, `ftruncate`, `fsync`/`fdatasync`), directory and
metadata calls, pipes (`pipe2`), `socket`/`socketpair`/`bind`/`connect`/
`listen`/`accept4`/`sendto`/`recvfrom` and the typed `setsockopt`/`getsockopt`
families, `epoll_create1`/`epoll_ctl`/`epoll_pwait2`, `eventfd2`,
`signalfd4`, `timerfd_*`, `inotify_*`, `memfd_create`, `pidfd_open`,
`splice`/`tee`/`sendfile`/`copy_file_range`, a `prctl` subset (name,
dumpable, no-new-privs), `landlock_*`, `getrandom`, clocks, and identity
getters. `std` adds files, TCP/UDP sockets, threads and synchronisation.
Consumers use these directly; the layer adds nothing here.

### 1.2 FFI-required, by consumer area

**(a) Process and namespaces** — needed by the shim/runtime (Phase 17,
`src/runtime-rs/crates/shim`, `.../runtimes`, `.../resource`) and by the
guest agent's container work (Phase 18, `src/agent/rustjail`: `process.rs`,
`container.rs`, `mount.rs`, `namespace.rs`, `capabilities.rs`, `seccomp.rs`,
`confine.rs`). Rattle cannot start a process at all (§7, gap G1). The layer
must provide, as coarse operations implemented on the foreign side, not as
raw syscalls exposed one by one:

- spawn a process with a stated argv/env, descriptor table and namespace /
  cgroup placement, returning a pidfd-style handle (never a bare pid the
  caller can confuse with another process);
- wait / reap and read the exit status losslessly (exit code, signal,
  core-dump bit as separate fields);
- create and enter namespaces and apply the confinement set the agent uses
  today (`unshare`/`setns`/`mount`/`pivot_root`, capability drop,
  `seccomp` filter install, cgroup placement) as one audited
  "confine-and-exec" operation per container start, so the ordering the
  Rust code gets right today cannot be reassembled wrongly by a caller.

**(b) Memory** — needed by Dragonball (Phase 20, `src/dragonball`, via
`vm-memory` `backend-mmap`) and by the runtime's shared filesystems
(Phase 17, `share_fs`). `mmap`, `munmap`, `mprotect` (and `madvise` where
the tree uses it) over files and anonymous memory, with the mapping owned
by the side that created it (§2.3).

**(c) KVM and devices** — needed by hypervisor control (Phase 19) and
Dragonball (Phase 20, `src/dragonball/src/kvm_context.rs`, `vcpu/`, `vm/`,
`device_manager/`, via `kvm-bindings`/`kvm-ioctls`). There is no generic
`ioctl` in the pinned release (§7, gap G1), so the layer provides the KVM
surface as named operations, one per ioctl family the tree actually uses:
open `/dev/kvm` and check API version; create VM; create/irq-chip and
device create; register guest memory regions (paired with (b)); create
vCPU, get/set vCPU state (regs, sregs, cpuid, msrs, events) as byte-exact
structures; `KVM_RUN` as its own operation (it does not return like a
normal call — exits are data, §2.2); IRQ line and ioeventfd/irqfd
registration; coalesced-mmio and memory-slot flags exactly as
`kvm-bindings` lays them out. The same named-operation treatment covers
the non-KVM device ioctls the tree uses (tun/tap setup, VFIO where the
hypervisor crates use it, vhost ioctls) — each is inventoried in 16-01
from the crates, not assumed.

**(d) Agent transport and fd passing** — needed by Phase 18. The agent
speaks ttrpc (`AgentService`, 42 methods in
`src/libs/protocols/protos/agent.proto`, plus `Health`) over vsock, and
passes descriptors (console, stdio, storage) between processes
(`src/agent/src/passfd_io.rs`, `pipestream.rs` in rustjail). The pinned
release has no `sendmsg`/`recvmsg`, so ancillary data (SCM_RIGHTS) cannot
cross natively (§7, gap G4). The layer provides send-fds / receive-fds as
named operations. Vsock itself needs no new axiom: `os::linux`'s `socket`
takes a numeric family, so an `AF_VSOCK` socket is created natively and
the `sockaddr_vm` bytes are marshalled by proved code (§7, gap G5).

**(e) Netlink and network setup** — needed by Phases 17/18
(`src/agent/src/netlink.rs`, `network.rs`; `src/runtime-rs/crates/resource/src/network`,
via `rtnetlink`/`netlink-packet-route`). Netlink is a socket protocol:
sockets are native (a), but the message build/parse is byte work the
proved core does; only the parts that are ioctls or namespace operations
fall under (a)/(c). 16-01 confirms per call site which side each falls.

**(f) containerd shim protocol** — needed by Phase 17. The shim is
*called by* containerd (`containerd-shim` / `containerd-shim-protos`,
sandbox API). Foreign code calling into Rattle is the one direction a
proved program cannot take (§7, gap G2), so this is **not** an FFI item:
it is a boundary-shape constraint recorded here and binding on Phase 17
(§6). The shim's outward calls (starting the runtime, signalling,
cgroup and mount work) are items (a)-(c).

### 1.3 The established Rattle pattern this layer follows

The security core sets the shape (`src/yakuza/verdict`, `ledger`,
`admission`, `anchor`, and the `verdictd` shell):

- a proved core crate: `#![total]`, pure, with `specs/*.antt` stating the
  rule and `proofs/*.antt` discharging the contracts on each function
  (`ensures { result ≡ specs.… }`);
- an I/O shell in the Rust dialect (`#![dialect(Rust)]`, as
  `verdictd/src/main.rt`), checked for memory safety, with no contract —
  "only its tests say what it does" — kept thin, with every decision
  delegated to the proved core;
- one Bazel target set per crate (`BUILD.bazel`, `rattle_library` +
  `rattle_test`), built and proved by the CI `rattle` job (§5.2).

The FFI layer is the same shape with one addition the core never needed:
the foreign side. Per PROJECT.md, foreign calls take their contract as an
axiom and the layer "is unverified and must stay small and audited"; per
the threat model, "foreign calls are kept few and tested". So the layer
is three parts, and only three:

1. **FFI-PROVED** (Rattle, `#![total]`): argument marshalling, result and
   error decoding, state machines for multi-call operations. This is
   where correctness lives and it is proved like the verdict core.
2. **FFI-SHIM** (Rust dialect / C, foreign side): the listed foreign
   calls themselves — the smallest code that can perform them, no
   decisions, no retries, no policy. Every function in it appears in the
   inventory (§1.2) with its contract stated as the axiom the proved side
   assumes.
3. **FFI-LIST**: the inventory as data in the repo (one entry per foreign
   call: name, contract reference, test reference), with a CI check that
   the list, the `extern` declarations and the verdict's `.axioms` output
   name exactly the same set (RTL-03 made mechanical).

## 2. Boundary rules

These rules bind every function that crosses the boundary, in both
directions, for the whole of v5.0. They are stated here once; Phases
17-20 inherit them (§6).

### 2.1 Totality

- No abort crosses the boundary in either direction. The proved side is
  `#![total]`; its marshalling and decoding functions return a value for
  every input, including malformed replies from the foreign side.
- The foreign side must not panic, unwind or `longjmp` past a Rattle
  frame (the pinned FFI rules forbid it: a panic in foreign code aborts
  the process, and a Rattle panic is a `SIGILL` process death). FFI-SHIM
  functions are written to the same standard as `verdictd`'s shell:
  every failure is a returned error (§2.2), never a trap.
- Totality has one named outside: the process can still die (OOM,
  `SIGKILL`, a fault in foreign code). That is a supervision fact, not a
  boundary result: consumers treat a dead FFI process exactly as the
  agent treats a lost verdict today — as failure, fail-closed, never as
  a default answer.

### 2.2 Error model (lossless)

- Errors cross as integer codes in a `repr(u32)`-style encoding, never
  as Rattle or Rust enums and never as `bool`-adjacent layouts: the
  pinned FFI rules state that foreign code's stray high bits in an enum
  make the import's axiom false, and layouts behind raw pointers are not
  checked (§7, gap G3).
- An OS error crosses as its raw `errno` value, unmapped. The proved
  side decodes exhaustively: each errno the operation can produce has a
  named case, and any other value decodes to `Unknown(errno)` carrying
  the number. No error is ever collapsed to a generic failure, and no
  success path may swallow one: a call that returns a value also returns
  the error slot, and the proved side must account for both.
- Structured results with more than one failure field (process exit:
  code / signal / core bit; `KVM_RUN` exits: reason plus the
  architecture payload) cross as fixed-layout byte structures the proved
  side parses totally — the verdict frame parser (Phase 5, fuzzed over
  its whole input space) is the model.

### 2.3 Ownership and lifetimes

- Each side frees only what it allocated (the pinned release gives each
  shared object its own heap; "free memory through the one that
  allocated it"). Buffers therefore cross as borrow-or-transfer, stated
  per call in the inventory: a borrowed buffer is valid only for the
  call; a transferred buffer names its one freeing operation, on the
  allocating side.
- Descriptors and handles are owned values on the proved side: one
  owner, closed exactly once by a listed close operation, and the proved
  state machine makes a second close or a use-after-close
  unrepresentable in the same way `verdict` makes a malformed frame a
  `Deny` rather than a trap. The foreign side never closes a descriptor
  it was lent.
- No reference, borrow or callback pointer crosses into foreign code and
  outlives the call. Callbacks into Rattle are prohibited for proved
  consumers (§7, gap G2); where a consumer genuinely needs one it is
  unproved by definition and is recorded as such in its own phase, never
  silently inside this layer.
- Foreign code runs on its caller's stack within the link's
  `--foreign-stack` allowance (default 100 KiB in the pinned release).
  The inventory states, per call, that the foreign implementation fits
  that allowance; deep or recursive foreign work is out of the layer by
  rule.

### 2.4 Proof obligations per boundary function

For each listed foreign call, 16-02 lands all of:

1. the contract stated in the crate's `specs/`, written as the axiom the
   verdict will list — read as the logic reads it (the pinned FFI guide's
   warning: a clause about state foreign code keeps in its own statics
   is easily false; state lives in a caller-owned struct);
2. the proved marshalling/decoding around it, with `ensures` tying the
   decoded result to the spec for every input, including foreign replies
   that are short, long or malformed;
3. a test in CI that calls the real foreign function (not a stand-in)
   and checks the contract's observable cases, including each named
   error;
4. the `.axioms` entry present in the built artefact's verdict output,
   so the set of assumptions a shipped binary rests on is a file a
   reviewer can diff (§5.2, the FFI list leg).

A foreign call missing any of the four is not part of the layer, and a
consumer calling one is a phase-16 defect, not a consumer shortcut.

## 3. Parity harness design

The harness exists to make RW-01 checkable: each replaced component
passes the baseline suite before the Rust one is removed. Its design
rules are fixed here so that no later phase can soften them.

### 3.1 Bound to the baseline suite as an artefact

- The harness runs **the Phase 2 baseline suite itself** — the suite
  authored from FND-04/FND-05 in W3-prep and frozen under version
  control, identified by its path in the repo and its frozen manifest
  (the manifest version recorded in `.planning/STATE.md` when the suite
  freezes, and re-checked at every harness run).
- The harness contains no copy, subset or re-implementation of the
  suite. A run names the suite's manifest version and the tree commit;
  a run against any other version is not a parity run.
- If the suite ever changes, its manifest version changes, and every
  parity claim made against the earlier version is re-opened (§6) —
  the comparison can never weaken by editing the yardstick.

### 3.2 Environment construction

A parity run builds the environment the suite was recorded in, with
exactly one substitution: the component under test is the Rattle one,
reached through this FFI layer. Concretely, per run the harness records:
the guest image identity (the measured image of Phase 8), the host and
kernel, the suite manifest version, the FFI boundary version (§6), and
the component substitution being tested. Everything else — guest
configuration, workload set, suite invocation — is the baseline's own,
invoked the baseline's own way.

### 3.3 Result recording

- Results are recorded per area, where the areas are the suite's own
  divisions as frozen in its manifest (lifecycle, exec, stdio, network,
  storage, signals, exit status — whatever the frozen manifest names;
  the harness does not invent areas).
- For each area the record states: baseline result (from the FND-05
  record, three consecutive passes), result with the substitution,
  and pass/fail against the baseline — not against an absolute
  expectation written in the harness.
- The record is written into the repo (path fixed in 16-04, under
  `.planning/` evidence or the suite's own evidence location, matching
  where W3 records the baseline) and cited by the consuming phase's
  write-back. A parity claim without this record does not exist.

### 3.4 Fixture runs are not parity

Before the gate (§4), the harness is exercised with fixture guests and
fixture workloads to prove its mechanics: environment construction,
suite invocation, per-area recording, failure reporting. Those runs are
**structural runs**. They are recorded as structural, in a record that
cannot be mistaken for a parity record (different heading, no baseline
comparison section), and they are never evidence for RW-01, for the
phase criterion, or for any later phase. The first record that may be
called parity is the first run, after the gate, against the real frozen
baseline in the environment of §3.2.

## 4. Build sequence, with the gate inside the phase

- **16-01 Inventory and boundary design.** The §1 inventory made
  exhaustive from the tree (every consumer call site in `src/runtime-rs`,
  the shim crates, `src/agent` incl. rustjail, `src/dragonball` incl.
  its crates), each entry classified NATIVE or FFI with its contract
  sketched; the FFI-LIST data file and its format; the §2 rules applied
  per entry. Docs + list only; no code beyond the list's schema check.
- **16-02 FFI scaffolding and proofs in CI.** The `ffi` crate set in
  `src/yakuza/` following §1.3: proved marshalling core, the FFI-SHIM
  implementations of the listed calls, Bazel targets, the CI legs of
  §5.2 green — including the deliberately-false-contract leg failing as
  designed (the Phase 3 pattern) and the axioms-diff leg.
- **16-03 Boundary tests.** Totality and error-losslessness tests over
  every boundary function: exhaustive or fuzzed marshalling inputs (the
  Phase 5 standard), each named error produced and decoded, ownership
  tests (double-close, use-after-close, transferred-buffer freed once)
  run against the real foreign side in CI.
- **16-04 Harness mechanics and fixture runs.** The harness of §3 built;
  structural runs only, recorded as structural (§3.4). At the end of
  this unit the phase is mechanically complete and evidentially empty,
  and says so in its write-back.
- **[GATE: a real baseline exists]** — FND-04 evidenced and the baseline
  suite frozen with three consecutive passes recorded (FND-05, W3-exec,
  owner-gated on D-C). The gate is checked, not assumed: the harness
  refuses a parity run unless the manifest version it is handed matches
  the frozen record in `.planning/STATE.md`. No unit after this gate
  starts before it, and no earlier unit's output is described as parity
  evidence while it is shut.
- **16-05 Parity execution.** The phase criterion run: process start,
  mmap and KVM ioctls exercised from Rattle through the layer in the
  §3.2 environment, and the baseline suite run against the FFI-layer
  environment, recorded per §3.3. This is the first parity record of
  v5.0 and the template Phases 17-20 copy.
- **16-06 Evidence write-back and downstream freeze.** STATE.md and this
  plan updated with what the evidence shows; the boundary version (§6)
  frozen as v1 with its FFI-LIST hash; the ROADMAP Phase 16 criterion
  ticked only on 16-05's record.

## 5. CI legs: what "all-green" means for this phase

### 5.1 The standing legs

"All-green CI" for any Phase 16 pull request is the repo's existing
definition: the `CI` workflow (`.github/workflows/yakuza-ci.yml`) with
its final `gate` job ("Yakuza CI") requiring success from every leg it
needs — `build-checks`, `govulncheck`, `agent-gate` ("Agent tests with
the verdict gate"), `repo-checks` ("Policy coverage and protocol
bindings"), `rattle` ("Rattle build and proofs", on GitHub-hosted
AVX2 runners per RTL-01 as amended), `ledger-proof` ("Expander proof of
the ledger"), `solana-anchor`, `icp-anchor`, `evm-witness` and
`runtime-gate` ("Runtime admission gate") — plus the pull-request
workflows that apply to the touched paths (`cargo-deny`, OSV-Scanner
(PR), CodeQL and the lint workflows) passing as branch protection
requires. Per the owner's variation for this programme, pull requests
skip Muse Code Actions: no review leg runs and no score is
claimed; merge is on all-green CI as defined here.

### 5.2 Legs this phase adds

Each is added to the `rattle` job's family or as a sibling job wired
into the same `gate` job's `needs`, so the definition above absorbs
them rather than growing a second one:

- **FFI build and proofs** — the `ffi` crates build and prove like the
  other security-core crates, false contract included.
- **FFI list check** — FFI-LIST, the `extern` declarations and the
  built artefacts' `.axioms` output name the same set; any drift fails.
- **Boundary tests** — §2's tests (16-03) run against the real foreign
  side on the GitHub-hosted runners.
- **Harness structural check** — the harness's fixture run (16-04)
  executes and its record is produced as a structural record; this leg
  exists before the gate and asserts mechanics only.
- **Parity leg (post-gate only)** — added in 16-05, running on the
  KVM-capable host the baseline runs on (not the GitHub-hosted
  runners), and absent — not skipped-green — until the gate opens.

## 6. Downstream contract (Phases 17-20)

What later phases may assume, and what they may not:

- **Assume**: the §1.2 operations exist behind the §2 rules; the proved
  marshalling pattern of §1.3; the harness of §3 runs the frozen suite
  and records per-area results; boundary version v1 (the FFI-LIST as
  frozen in 16-06) is stable.
- **Boundary versioning rule**: any change to the boundary — a call
  added, removed, or a contract, encoding or ownership rule changed —
  increments the boundary version and **re-opens parity for every
  consumer**: each of Phases 17-20 that has recorded parity against the
  earlier version must re-run §3 against the new version before its
  RW-01 claim stands again. There is no "minor" boundary change.
- **The shim shape constraint (from gap G2)**: a component that foreign
  code calls into cannot be a proved Rattle program. Phase 17's shim
  must therefore be shaped as a Rattle *process* speaking the shim
  protocol, behind the thinnest unproved adapter, or be recorded as
  unproved — Phase 16 names the constraint; Phase 17's plan must answer
  it explicitly.
- **What re-opens Phase 16**: a boundary-version change (above); a
  baseline-suite manifest change (§3.1); a Rattle toolchain pin change
  that alters the §7 capability facts (each gap is stated against the
  pinned release, and a new pin requires the note to be re-derived);
  or a consumer needing a foreign call the inventory did not list —
  that call enters through a Phase 16 unit, never directly in the
  consumer.

## 7. Rattle capability research note (pinned release)

Derived from the pinned release's own artefacts: `rattle/docs/GUIDE.md`
("What is missing"), `rattle/docs/THREAT_MODEL.md` and
`THREAT_MODEL_DETAILS.md` ("With foreign code"),
`rattle/compiler/backend/abi/ffi/README.md`, and
`rattle/library/std/src/os/linux.rt` / `process.rt`. The local rattle
repo HEAD is the pinned commit, so these are the artefacts
`fetch-rattle.sh` builds against.

**What the pinned release provides**

- A broad contracted syscall surface in `os::linux` (§1.1), a full
  `std` (files, sockets, threads, synchronisation), and a proved-core +
  Rust-dialect-shell split that the security core already uses.
- A real FFI: `extern "C"` and `extern "Rust"` blocks, `safe`/`unsafe`
  imports with contracts, generated Rust shims (`rattle shims`), Bazel
  `cc_deps`/`rust_deps`, and a verdict that lists every foreign contract
  it assumed in a `.axioms` file beside the executable.

**Gaps that shape this design**

- **G1 — The criterion calls are exactly the missing ones.** The guide
  states the library "can't start a process" and `os::linux` "doesn't
  have `mmap` or `io_uring`"; the source confirms no `clone`/`fork`/
  `execve`, no `mmap`/`munmap`/`mprotect`, no `mount`/`unshare`/`setns`,
  and no generic `ioctl` (only six fixed ones: `ioctl_ficlone`,
  `ioctl_fionbio`, `ioctl_fionread`, `ioctl_tcgets`, `ioctl_tiocgwinsz`,
  `ioctl_tiocoutq`). Process start, mmap and KVM ioctls — the phase's
  own criterion — are all foreign calls. Consequence: §1.3's discipline
  (few, coarse, listed, tested) is not optional; the axiom set *is* the
  layer's trusted base, and 16-01's job is to make it small.
- **G2 — No proved callbacks.** "A program that foreign code calls into
  needs `proved = False`"; a verdict with axioms refuses an
  `extern "C" fn` and pointers to one; `rattle_join` builds are
  unproved. Consequence: the boundary is one-way for proved code
  (Rattle calls out; nothing calls in), and the containerd-called shim
  inherits the shape constraint recorded in §1.2(f) and §6.
- **G3 — Layout and enum hazards are the caller's problem.** Foreign
  `bool`s are masked, enums are not; nothing checks a type's layout
  behind a raw pointer. Consequence: §2.2's integer-only error encoding
  and fixed-layout byte structures.
- **G4 — No ancillary data.** No `sendmsg`/`recvmsg` in `os::linux`, so
  descriptor passing (SCM_RIGHTS) — which the agent and rustjail use —
  must be a listed foreign operation (§1.2(d)), not an assumption.
- **G5 — Vsock is half-native.** `socket` takes a numeric family, so
  `AF_VSOCK` works at the raw layer, but `std`'s net has no vsock
  address type. Consequence: `sockaddr_vm` marshalling is proved byte
  work in FFI-PROVED; no new axiom is needed for the socket itself.
- **G6 — Foreign execution conditions.** Foreign code runs on the
  caller's stack (`--foreign-stack`, 100 KiB default), must not unwind
  or return twice (`setjmp`/`vfork` class imports are excluded), a
  `fork`ed child may not return into Rattle code, and each linked
  shared object owns its heap. Consequence: §2.1/§2.3 as written, and
  process start is designed as spawn-from-the-shim (the foreign side
  performs the clone/exec sequence), never as fork-from-Rattle.

No gap found makes the phase impossible as ROADMAP states it. G1 and G2
together fix its shape: a small, coarse, one-way, fully listed foreign
surface, with proved code doing everything except the listed calls
themselves.
