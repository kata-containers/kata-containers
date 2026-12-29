# Requirements: Yakuza

## Foundation
- **FND-01**: Public repository with upstream Kata history and Apache-2.0 notices kept.
- **FND-02**: CI builds and tests the Rust components from a clean checkout.
- **FND-03**: A pull request merges only with green CI and a 5/5 Muse review score.
- **FND-04**: The unmodified Kata runtime runs a container in a KVM guest on the build host.
- **FND-05**: A behaviour test suite records the baseline that replacements must match.

## Rattle
- **RTL-01**: The Rattle toolchain is pinned; its builds and proofs run on GitHub-hosted AVX2 runners. Local execution on the Texas build host is not required — Texas has no AVX2 and the pinned compiler dies with SIGILL there.
- **RTL-02**: CI checks every Rattle proof; no `--unproved` artifact is released.
- **RTL-03**: Every foreign call is listed, has a stated contract and is tested.

## Security core
- **SEC-01**: A threat model covers malicious workload and malicious host, with each claim tied to a test.
- **SEC-02**: Every host-to-agent request is checked by a deny-by-default policy.
- **SEC-03**: The policy engine is total on any input and its decision rule is proved.
- **SEC-04**: Sandbox actions form a hash chain; any removed, reordered or edited record is detected.
- **SEC-05**: Guest images are reproducible, signed, and refused when the measurement differs.

## Web3 control plane
- **W3-01**: Ledger checkpoints anchor on Solana devnet and ICP; verification needs both to match.
- **W3-02**: A deploy starts only with a valid authorisation from an on-chain policy.
- **W3-03**: Revoking the authorisation stops the running sandbox and blocks restarts.
- **W3-04**: Secrets are released only when t of n independent verifiers agree.
- **W3-05**: A sandbox rolls back to a snapshot bound to a ledger checkpoint.
- **W3-06**: No signing key is stored inside a workload's reach.
- **W3-07**: A ledger segment has an Expander proof that a verifier accepts, and refuses when any
  record is changed. Expander runs as a separate program.
- **W3-08**: Checkpoints are also anchored on EXPchain testnet and witnessed through zkBridge;
  neither replaces a W3-01 anchor, and either can be switched off.
- **W3-09**: A workload that asks for it gets a zkPyTorch proof of its model inference.
- **W3-10**: Paid Realm work can settle privately through Ocash, only on the owner's action.
- **W3-11**: Hosted proving (Proof Cloud) is off by default and receives no private data.

## Trusted execution (gated on hardware)
- **TEE-01**: SEV-SNP or TDX evidence is verified by proven Rattle code.
- **TEE-02**: A confidential guest boots and the host cannot read its memory, shown by test.
- **TEE-03**: A quorum of independent verifiers records attestation results on chain.

## Rattle rewrite
- **RW-01**: Each replaced component passes the baseline suite before the Rust one is removed.
- **RW-02**: Replaced: shim and runtime, guest agent, hypervisor control, Dragonball VMM.

## Deployment
- **DEP-01**: Nomad schedules Yakuza sandboxes.
- **DEP-02**: Realm deploys into Yakuza and Yakuza enforces admission and revocation.
