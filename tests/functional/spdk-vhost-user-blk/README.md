# SPDK vhost-user-blk functional test

This suite is run manually on a host with KVM, hugepages, a running
containerd, and a locally built SPDK target. It exercises the runtime-rs
Cloud Hypervisor SPDK direct-volume path.

## Prerequisites

- `KATA_HYPERVISOR=clh-runtime-rs` and the matching Kata runtime handler.
- `/dev/kvm` accessible to the user running the test.
- `/dev/hugepages` mounted as `hugetlbfs`.
- Enough free hugepages for the guest and SPDK memory. The script detects the
  host hugepage size and reserves what is missing; the defaults need about
  1296 2 MiB pages.
- SPDK v26.09 (tracked as `.externals.spdk` in `versions.yaml`) with
  `build/bin/vhost` or `build/bin/spdk_tgt` and `scripts/rpc.py`.
- `containerd`, `ctr`, `kata-ctl`, `jq`, `openssl`, `e2fsprogs`, and
  `journalctl` with access to the systemd journal.
- Network access to the test image registry.

## Run

```bash
cd tests/functional/spdk-vhost-user-blk

sudo KATA_HYPERVISOR=clh-runtime-rs \
  KATA_CONFIG_PATH=/opt/kata/share/defaults/kata-containers/runtime-rs/configuration.toml \
  SPDK_DIR=/opt/spdk \
  ./spdk-vhost-user-blk.sh
```

The script creates a temporary Kata configuration drop-in that enables guest
hugepages, reserves host hugepages, starts SPDK, and removes all of those
resources on exit. `ITERATIONS` defaults to 5.

Each iteration writes a deterministic 32 MiB payload, reads it from a new VM,
verifies the SHA-256, waits for the SPDK session to disappear, and reads the data
back from the backing image with `debugfs`. A `directvol` control ensures the
regular block path still works.
