# Project State: Yakuza

- Milestone: v1.0 Foundation. Its code is landed; the phases that follow it in
  ROADMAP.md have landed as code too, and a phase is marked complete there only
  when its own success criteria are evidenced.
- Current position (2026-12-26): main carries PRs #1 to #27. In place: the
  repository and merge gates (#1, #6, #14), the threat model (#2), the verdict
  core and service (#3), the Rattle proof CI on GitHub-hosted runners (#5,
  #22), the guest agent's verdict gate and deny-by-default policy (#7, #9),
  the gated guest image (#8), the tamper-evident ledger (Phase 7: plans 07-01
  to 07-03, PRs #11, #12, #13, and the wave-2 ledger commits in #27), the
  two-chain anchoring (#16 to #19) and deploy admission and revocation (#23
  to #25).
- Phase 2 (Kata baseline on KVM) is still blocked on root setup on the build
  host by the owner. Several later phases' success criteria call for runtime
  evidence (a baseline suite run, a KVM guest run) that has not been recorded,
  so their ROADMAP checkboxes stay open until it is. Phase 1's second
  criterion is also not met as written while the owner's merge-on-green-CI
  ruling (2026-12-25, review leg skipped) stands.
- Finish-list (Realm Fix + Yakuza Finish programme, Wave 3, 2026-12-25/26):
  PR #14 (CI gate hardening) and PR #27 (ledger wave 2) merged on green CI
  under that ruling; no 5/5 claimed. feat/agent-verdict-gate wave 2 was
  verified fully superseded by main and retired (archive tag
  archive/feat-agent-verdict-gate-wave2). The fix/agent-confine residuals were
  verified landed or net-zero and retired (archive tag
  archive/fix-agent-confine-residual). PR #6 was merged by the owner-side
  flow (536944411).
- Decisions D1 to D3 are settled (PROJECT.md).
- Tracking: this .planning record is the record for Yakuza. (The earlier
  "Linear and Notion: not synced" line is dropped; write-backs go against the
  repo record only.)

## W2 housekeeping and small evidence (2026-12-29, Kata-in-Rattle continuation)

Executed by the W2 seat under a fresh Realm binding PASS for this
workspace (receipt: sota-realm-bound evidence,
yakuza-binding-receipt-2026-12-29-provision.json; the sandbox was
brought up by the provisioning run and the probe that followed it
passed).

- PR #31 (osv-scanner 2.8.1): a review score DOES exist, correcting
  the W1 review's note — driver 3/5 on head f3e43f641, three findings,
  all dispositioned by the author as evidenced stale at head. W2
  recorded the score as achieved, dispositioned the findings, and
  marked the PR ready (comment 8169982531). Its merge holds on the
  owner's D-A decision (this repo's FND-03 driver-score gate versus
  the standing merge-on-green-CI rule — the same tension STATE.md
  already records for Phase 1 criterion 2).
- OSV-Scanner (Scheduled) failing on main: root cause found, not a
  rerun. With scanner 2.3.8 and --call-analysis=none, the scanner
  still attempts Go call analysis on src/runtime/go.mod; the image's
  Go 1.26.2 (GOTOOLCHAIN=local) cannot load a module requiring Go
  1.26.12, the scan records an error and exits 127 despite zero
  findings. The fix is PR #31 (2.8.1 plus --no-call-analysis=all);
  ablation in the dispatch history isolates the flag change as the
  fix. Proof: run 52422480583, scheduled workflow dispatched on the
  fix branch, success. Main goes green when #31 merges.
- Phase 5 criterion 1 evidence (PR #32): the frame parser is fuzzed
  over its whole input space — all 16,777,216 three-byte frames
  against two policies, every shorter frame, and 50,000 deterministic
  random frames and policy texts — in CI, where the theorem step also
  proves the tests as written: Rattle build and proofs job, run
  52428380359, success; verdict_test PASSED in 0.2s. Review history
  on the PR: reviewer 5/5, driver 3.5/5 from four findings that are
  fixed or evidenced stale at head and are carried verbatim by the
  review ledger without re-verification (the defect also seen on
  Ultrathink #625/#629). The PR's merge holds on D-A with #31.
- Phase 8 evidence (scratch, /data/administrator/scratch/yakuza-w2):
  verdictd refuses to start on a one-byte change to a method line of
  the shipped policy (nothing served, no ledger created; comment
  bytes are not read by the format; a digit-to-digit change parses
  and would silently alter the policy — the file's protection is the
  measured image). Twin gated rootfs builds of this commit: file
  manifests identical (7,004 entries) and 5,735 of 5,737 files
  byte-identical, the kata-agent binary included; the two differing
  files are /etc/hostname (the builder container's ID) and
  osbuilder.yaml's rootfs-creation-time, both by construction.
- D-B evidence: the published Rattle compiler for the pinned release
  dies with SIGILL on the Texas host (no AVX2) in the bodies step for
  @rattle//library/core; the rattle README puts a from-source
  bootstrap at 4-6 hours and it also needs AVX2. Local Rattle builds
  and tests are not possible on Texas; GitHub-hosted CI is the only
  execution surface, which is where the Phase 5 evidence above ran.
- W3 (Phase 2 baseline) not started: it is owner-gated on D-C (root
  setup on the Texas build host).
- D-B settled (owner ruling, 2026-12-29): RTL-01 is amended in
  REQUIREMENTS.md — Rattle builds and proofs run on GitHub-hosted
  AVX2 runners and local execution on the Texas build host is not
  required. ROADMAP Phase 3's "an AVX2 build host" dependency is read
  as those runners. D-A was settled the same day (the standing merge
  rule governs over FND-03): PRs #31, #32 and this write-back's
  predecessor #33 merged on green CI with their scores recorded as
  achieved.

## W4 plan-first: Phase 16 phase plan (2026-12-30, Kata-in-Rattle continuation)

Executed by the W4 seat under a fresh Realm binding PASS for this
workspace (receipt: sota-realm-bound evidence,
yakuza-binding-receipt-2026-12-30-w4plan.json, verdict pass; the
provisioning run reported the workspace PROVEN and the probe that
followed it passed). Texas governor: advisory PASS for lane
yakuza-kata-rattle-2026-12-29-w4plan (window closed, mode advisory).

- Phase 16's phase plan is authored at `.planning/phase-16-plan.md`
  and the ROADMAP Phase 16 Plans line now names its six units
  (16-01 to 16-06). This unit is plan authoring only: no FFI code and
  no harness code were written.
- The plan grounds its FFI inventory in the tree as it stands
  (src/runtime-rs incl. the shim crates, src/agent incl. rustjail,
  src/dragonball incl. its crates) and its capability claims in the
  pinned Rattle release (RATTLE_COMMIT 3237c149). Two findings shape
  the design and are recorded in the plan (section 7): the pinned
  library cannot start a process and has no mmap or generic ioctl —
  the phase criterion calls are exactly the foreign ones — and a
  program foreign code calls into cannot be proved, which makes the
  boundary one-way for proved code and constrains Phase 17's shim
  shape.
- The parity gate is drawn inside the phase (unit 16-05): parity
  execution waits on W3-exec (FND-04/FND-05, owner-gated on D-C);
  units 16-01 to 16-04 proceed without it and their fixture runs are
  recorded as structural, never as parity evidence.
- W4 continues from this plan: FFI scaffolding (16-02) and harness
  mechanics (16-04) are the next units; parity execution (16-05)
  remains gated on D-C.
