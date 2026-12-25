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

Drop-ins are layered: `10-*` files set the platform base, `20-*` files overlay OCI version and other adjustments, and `30-*` files select the runtime API or image layer verification. You can combine multiple drop-ins (e.g. `10-non-coco-drop-in.json` + `20-oci-1.2.1-drop-in.json`).

| Drop-in file | Use case |
|--------------|----------|
| `10-non-coco-drop-in.json` | Non-confidential guest (e.g. standard VMs) |
| `10-non-coco-aks-drop-in.json` | Non-confidential guest on AKS |
| `10-non-coco-aks-cbl-mariner-drop-in.json` | Non-confidential guest on AKS with CBL-Mariner host |
| `20-oci-1.2.0-drop-in.json` | OCI bundle version 1.2.0 |
| `20-oci-1.2.1-drop-in.json` | OCI bundle version 1.2.1 (e.g. k3s, rke2, NVIDIA GPU) |
| `20-oci-1.3.0-drop-in.json` | OCI bundle version 1.3.0 (e.g. containerd 2.2.x, CBL-Mariner) |
| `30-allow-unsafe-variables-drop-in.json` | Pods reading `spec.nodeName`, `metadata.uid`, `resourceFieldRef` or unresolved annotations |
| `30-sandbox-api-drop-in.json` | Pods created through the Sandbox API (containerd `shim` sandboxer) |
| `30-host-erofs-dm-verity-drop-in.json` | Host-pulled EROFS layers bound to their dm-verity root hashes; also set `cluster_config.pause_container_image` |

`cluster_config.runtime_api` states which API creates the pods, and a policy only admits pods created through that one. It is `task` in `genpolicy-settings.json`, for containerd's default `podsandbox` sandboxer and for CRI-O: the policy allows the host-shared sources for `/etc/hostname` and `/etc/resolv.conf`, and has an entry for the pause container. With `sandbox`, for handlers that use containerd's `shim` sandboxer, it allows the guest-local sources instead and has no pause container entry. There is no setting that admits both, so pods of a handler whose sandboxer does not match the policy are rejected.

Request/exec overrides (e.g. allowing `kubectl exec` or specific ttRPC requests) are not shipped as drop-in examples; build your own drop-in or merge the needed `request_defaults` into a local file in `genpolicy-settings.d/`.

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
