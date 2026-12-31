# Example drop-ins for genpolicy settings

Copy the drop-in file(s) you need into the `genpolicy-settings.d/` subdirectory next to your `genpolicy-settings.json`, then point `genpolicy -j` at the parent directory. For example:

```
my-settings/
  genpolicy-settings.json
  genpolicy-settings.d/
    10-non-coco-drop-in.json
    20-oci-1.2.1-drop-in.json
```

```sh
genpolicy -j my-settings/ ...
```

Each drop-in is an [RFC 6902 JSON Patch](https://datatracker.ietf.org/doc/html/rfc6902): a JSON array of operations (`add`, `remove`, `replace`, `move`, `copy`, `test`). Use `replace` for existing paths, `add` for new keys or array append (path ending in `/-`), and optional `test` to assert values before changing them.

Drop-ins are layered: `10-*` files set the platform base, `20-*` files overlay OCI version and other adjustments, and `30-*` files adjust runtime settings, including the runtime API. You can combine multiple drop-ins (e.g. `10-non-coco-drop-in.json` + `20-oci-1.2.1-drop-in.json`).

| Drop-in file | Use case |
|--------------|----------|
| `10-non-coco-drop-in.json` | Non-confidential guest (e.g. standard VMs) |
| `10-non-coco-aks-drop-in.json` | Non-confidential guest on AKS |
| `10-non-coco-aks-cbl-mariner-drop-in.json` | Non-confidential guest on AKS with CBL-Mariner host |
| `20-oci-1.2.0-drop-in.json` | OCI bundle version 1.2.0 |
| `20-oci-1.2.1-drop-in.json` | OCI bundle version 1.2.1 (e.g. k3s, rke2, NVIDIA GPU) |
| `20-oci-1.3.0-drop-in.json` | OCI bundle version 1.3.0 (e.g. containerd 2.2.x, CBL-Mariner) |
| `30-allow-unsafe-variables-drop-in.json` | Pods reading `spec.nodeName`, `metadata.uid`, `resourceFieldRef` or unresolved annotations |
| `30-deny-copyfile-drop-in.json` | Workloads that do not need the agent's `CopyFile` request |
| `30-guest-file-mounts-drop-in.json` | Rust runtime with `[runtime].enable_guest_file_mounts = true` and no shared filesystem |
| `30-watchable-volume-images-drop-in.json` | Rust runtime with `[runtime].enable_watchable_volume_images = true` and no shared filesystem |
| `30-sandbox-api-drop-in.json` | Pods created through the Sandbox API (containerd `shim` sandboxer) |

`cluster_config.runtime_api` selects the container manager API. The default, `task`, is for containerd's `podsandbox` sandboxer and CRI-O; it includes a pause container. Use `sandbox` for containerd's `shim` sandboxer, which has no pause container and can mount guest-local hostname and DNS templates directly.

By default, policy expects the existing mount sources. Apply the guest-file
drop-in only when targeting a Rust runtime that has explicitly enabled guest
file mounts and uses `shared_fs = "none"`. This choice is independent of the
platform base.

The guest-file overlay also expects guest-created directories for empty image
volumes. Kubernetes `emptyDir` subpath mounts keep their existing policy.

Recognized Kubernetes hosts and termination-log mounts and containerd hostname and
resolver mounts can reach the agent without a source. If the runtime cannot
convert a mount (for example, because no guest DNS template exists), it still
uses the original copy path. Explicit workload volumes keep their own mount
policy. With the Sandbox API, the agent receives the pod name and namespace
with `SetSandboxHosts` before creating the first container and validates them
against the policy.

Genpolicy checks sandbox lifecycle and identity for `SetSandboxHosts`, not the host-provided `/etc/hosts` entries. The agent chooses the template path and rejects changes after the first successful write.

By default, genpolicy expects ConfigMap, Secret, projected, and Downward API
volumes to be shared or copied. Apply the watchable-volume overlay only when
the target Rust runtime opts into EROFS volume images and uses no shared
filesystem. This overlay is independent of the guest-file overlay.

EROFS volumes are mounted read-only and `noexec`. Genpolicy does not pin their
dm-verity root hashes, so do not treat their contents as trusted code.
Shared volumes containing sealed secrets also use a guest-private copy, so
updates to ordinary files in those volumes are not visible until the container
is recreated.

Install `mkfs.erofs` (`erofs-utils`) and `veritysetup` (`cryptsetup-bin` on
Debian and Ubuntu) on the **host**, on the runtime shim's `PATH`. These tools
are required for watchable volumes even when containerd uses a different
snapshotter. The guest agent must be built with `USE_DEVMAPPER=yes`, and its
kernel must support EROFS and dm-verity.

The deny-CopyFile drop-in rejects all `CopyFile` requests. It does not change
runtime mount handling. Use it only after verifying that the target runtime and
workload do not issue `CopyFile`. The guest-file and watchable-volume overlays
do not guarantee this: for example, `emptyDir` mounts using `subPathExpr` can still need
`CopyFile` when there is no shared filesystem. Without the denial drop-in, the
default `CopyFile` policy is unchanged.

To allow `kubectl exec` or other ttRPC requests, build your own drop-in with
the needed `request_defaults` in `genpolicy-settings.d/`.

## Unsafe variables

By default, genpolicy refuses to generate a policy for a pod that sets an env
variable from one of the fields below, or passes such a variable on the command
line (e.g. `args: ["--node=$(NODE_NAME)"]`). This protects the confidentiality
and integrity of the workload:

| Setting | Field |
|---------|-------|
| `node-name` | `fieldRef: spec.nodeName` |
| `pod-uid` | `fieldRef: metadata.uid` |
| `resource-field` | `resourceFieldRef` (e.g. `limits.cpu`) |
| `missing-annotation` | `fieldRef` to an annotation missing from the input YAML |

To generate a policy for such a pod anyway, enable the matching settings in
`allow_unsafe_variables`, for example with
`30-allow-unsafe-variables-drop-in.json`. Prefer enabling only the entries your
workloads need, rather than copying the whole drop-in.

**Warning** Enabling a setting has a cost. genpolicy cannot know these values
in advance, so it writes a placeholder instead, and the policy accepts **any
value the host supplies** for that variable. Worse, it also accepts **any
command-line argument** the value is substituted into, so the host can replace
an argument such as `--node=$(NODE_NAME)` entirely.
