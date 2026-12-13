# Pod Annotations

Kata Containers gives users freedom to customize at per-pod level, by setting
a wide range of Kata specific annotations in the pod specification.

Some annotations may be [restricted](#restricted-annotations) by the
configuration file for security reasons, notably annotations that could lead the
runtime to execute programs on the host. Such annotations are marked with _(R)_ in
the tables below.

## Kata Configuration Annotations

There are several kinds of Kata configurations and they are listed below.

### Global Options

| Key | Value Type | Comments |
|-------| ----- | ----- |
| `io.katacontainers.pkg.oci.bundle_path` | string | OCI bundle path |
| `io.katacontainers.pkg.oci.container_type`| string | OCI container type. Only accepts `pod_container` and `pod_sandbox` |

### Runtime Options

| Key | Value Type | Comments |
|-------| ----- | ----- |
| `io.katacontainers.config.runtime.experimental` | `boolean` | determines if experimental features enabled |
| `io.katacontainers.config.runtime.disable_guest_seccomp`| `boolean` | determines if `seccomp` should be applied inside guest |
| `io.katacontainers.config.runtime.experimental_envd` | JSON object | starts envd in a workload container with `KATA_ENVD_ENABLED=true`. Takes a required `args` array (runtime-rs only, experimental). See [Run envd inside a container](how-to-use-kata-envd.md). |
| `io.katacontainers.config.runtime.disable_new_netns` | `boolean` | determines if a new netns is created for the hypervisor process |
| `io.katacontainers.config.runtime.internetworking_model` | string| determines how the VM should be connected to the container network interface. Valid values are `macvtap`, `tcfilter`, `l3forwarding` (runtime-rs only, experimental) and `none` |
| `io.katacontainers.config.runtime.sandbox_cgroup_only`| `boolean` | determines if Kata processes are managed only in sandbox cgroup |
| `io.katacontainers.config.runtime.enable_pprof` | `boolean` | enables Golang `pprof` for `containerd-shim-kata-v2` process |
| `io.katacontainers.config.runtime.create_container_timeout` | `uint64` | the timeout for create a container in `seconds`, default is `60` |
| `io.katacontainers.config.runtime.experimental_force_guest_pull` | `boolean` | forces the runtime to pull the image in the guest VM, default is `false`. This is an experimental feature and might be removed in the future. |

### Agent Options

| Key | Value Type | Comments |
|-------| ----- | ----- |
| `io.katacontainers.config.agent.enable_tracing` | `boolean` | enable tracing for the agent |
| `io.katacontainers.config.agent.container_pipe_size` | uint32 | specify the size of the std(in/out) pipes created for containers |
| `io.katacontainers.config.agent.kernel_modules` | string | the list of kernel modules and their parameters that will be loaded in the guest kernel. Semicolon separated list of kernel modules and their parameters. These modules will be loaded in the guest kernel using `modprobe`(8). E.g., `e1000e InterruptThrottleRate=3000,3000,3000 EEE=1; i915 enable_ppgtt=0` |
| `io.katacontainers.config.agent.cdh_api_timeout` | uint32 | Go runtime timeout in seconds for Confidential Data Hub (CDH) API service, default is `50` |
| `io.katacontainers.config.agent.cdh_api_timeout_ms` | uint32 | runtime-rs timeout in milliseconds for Confidential Data Hub (CDH) API service, default is `50000` |

### Hypervisor Options

Hypervisor annotations must be explicitly allowed in the Kata runtime
configuration. Each `enable_annotations` entry is a regular expression matched
against the part of the annotation key after
`io.katacontainers.config.hypervisor.`. Matching does not have to cover the
entire name: `enable_iommu` also matches `enable_iommu_platform`.

Use `^` and `$` to match an exact name:

```toml title="/path/to/configuration.toml"
# Allow only these exact hypervisor annotation names.
enable_annotations = ["^enable_iommu$", "^kernel_params$"]
```

!!! note "Containerd annotation forwarding"
    Containerd must also forward an annotation before Kata can apply it.
    Containerd's annotation filters use glob patterns, not regular expressions.
    When configuring containerd directly, use the full annotation keys, such as
    `io.katacontainers.config.hypervisor.enable_iommu`.

    With `kata-deploy`, exact keys can also be added using
    `containerd.extraPodAnnotations`, as described in the
    [Helm configuration](../helm-configuration.md#containerd-pod-annotations).

Warning: do not enable `virtio_fs_extra_args` in `enable_annotations` unless you fully trust all annotation sources. Passing arbitrary `virtiofsd` options can be abused for malicious host-side behavior.

| Key | Value Type | Comments |
|-------| ----- | ----- |
| `io.katacontainers.config.hypervisor.asset_hash_type` | string | the hash type used for assets verification, default is `sha512` |
| `io.katacontainers.config.hypervisor.block_device_cache_direct` | `boolean` | Denotes whether use of `O_DIRECT` (bypass the host page cache) is enabled |
| `io.katacontainers.config.hypervisor.block_device_cache_noflush` | `boolean` | Denotes whether flush requests for the device are ignored |
| `io.katacontainers.config.hypervisor.block_device_cache_set` | `boolean` | cache-related options will be set to block devices or not |
| `io.katacontainers.config.hypervisor.block_device_driver` | string | the driver to be used for block device, valid values are `virtio-blk`, `virtio-scsi`, `nvdimm`|
| `io.katacontainers.config.hypervisor.blk_logical_sector_size` | uint32 | logical sector size in bytes reported by block devices to the guest (0 = hypervisor default, must be a power of 2 between 512 and 65536) |
| `io.katacontainers.config.hypervisor.blk_physical_sector_size` | uint32 | physical sector size in bytes reported by block devices to the guest (0 = hypervisor default, must be a power of 2 between 512 and 65536) |
| `io.katacontainers.config.hypervisor.cpu_features` | `string` | Comma-separated list of CPU features to pass to the CPU (QEMU) |
| `io.katacontainers.config.hypervisor.cpu_model` | `string` | CPU model passed to QEMU's `-cpu` option, for all architectures and protection types (runtime-rs QEMU only, default is `host`). See [Guest CPU model](#guest-cpu-model) |
| `io.katacontainers.config.hypervisor.default_max_vcpus` | uint32| the maximum number of vCPUs allocated for the VM by the hypervisor |
| `io.katacontainers.config.hypervisor.default_memory` | uint32| the memory assigned for a VM by the hypervisor in `MiB` |
| `io.katacontainers.config.hypervisor.default_vcpus` | float32| the default vCPUs assigned for a VM by the hypervisor |
| `io.katacontainers.config.hypervisor.disable_block_device_use` | `boolean` | disable hotplugging host block devices to guest VMs for container rootfs (Go runtime only) |
| `io.katacontainers.config.hypervisor.disable_image_nvdimm` | `boolean` | specify if a `nvdimm` device should be used as rootfs for the guest (QEMU) |
| `io.katacontainers.config.hypervisor.disable_vhost_net` | `boolean` | specify if `vhost-net` is not available on the host |
| `io.katacontainers.config.hypervisor.enable_hugepages` | `boolean` | if the memory should be `pre-allocated` from huge pages |
| `io.katacontainers.config.hypervisor.enable_iommu_platform` | `boolean` | enable `iommu` on CCW devices (QEMU s390x) |
| `io.katacontainers.config.hypervisor.enable_iommu` | `boolean` | enable `iommu` on Q35 (QEMU x86_64) |
| `io.katacontainers.config.hypervisor.enable_iothreads` | `boolean`| enable IO to be processed in a separate thread. Supported currently for virtio-`scsi` driver |
| `io.katacontainers.config.hypervisor.enable_mem_prealloc` | `boolean` | the memory space used for `nvdimm` device by the hypervisor |
| `io.katacontainers.config.hypervisor.enable_vhost_user_store` | `boolean` | enable vhost-user storage device (QEMU) |
| `io.katacontainers.config.hypervisor.vhost_user_reconnect_timeout_sec` | `string`| the timeout for reconnecting vhost user socket (QEMU)
| `io.katacontainers.config.hypervisor.enable_virtio_mem` | `boolean` | enable virtio-mem (QEMU) |
| `io.katacontainers.config.hypervisor.entropy_source` (R) | string| the path to a host source of entropy (`/dev/random`, `/dev/urandom` or real hardware RNG device) |
| `io.katacontainers.config.hypervisor.firmware_hash` | string | container firmware SHA-512 hash value |
| `io.katacontainers.config.hypervisor.firmware` | string | the guest firmware that will run the container VM |
| `io.katacontainers.config.hypervisor.firmware_volume_hash` | string | container firmware volume SHA-512 hash value |
| `io.katacontainers.config.hypervisor.firmware_volume` | string | the guest firmware volume that will be passed to the container VM |
| `io.katacontainers.config.hypervisor.guest_hook_path` | string | the path within the VM that will be used for drop in hooks |
| `io.katacontainers.config.hypervisor.cold_plug_vfio` | string | VFIO cold-plug mode; valid values are `no-port`, `bridge-port` (Go runtime only), `root-port`, `switch-port` (Go runtime only) |
| `io.katacontainers.config.hypervisor.hot_plug_vfio` | string | VFIO hot-plug mode (Go runtime only); valid values are `no-port`, `bridge-port`, `root-port`, `switch-port` |
| `io.katacontainers.config.hypervisor.hypervisor_hash` | string | container hypervisor binary SHA-512 hash value |
| `io.katacontainers.config.hypervisor.image_hash` | string | container guest image SHA-512 hash value |
| `io.katacontainers.config.hypervisor.image` | string | the guest image that will run in the container VM |
| `io.katacontainers.config.hypervisor.initrd_hash` | string | container guest initrd SHA-512 hash value |
| `io.katacontainers.config.hypervisor.initrd` | string | the guest initrd image that will run in the container VM |
| `io.katacontainers.config.hypervisor.jailer_hash` | string | container jailer SHA-512 hash value |
| `io.katacontainers.config.hypervisor.jailer_path` (R) | string | the jailer that will constrain the container VM |
| `io.katacontainers.config.hypervisor.kernel_hash` | string | container kernel image SHA-512 hash value |
| `io.katacontainers.config.hypervisor.kernel_params` | string | additional guest kernel parameters |
| `io.katacontainers.config.hypervisor.kernel` | string | the kernel used to boot the container VM |
| `io.katacontainers.config.hypervisor.machine_accelerators` | string | machine specific accelerators for the hypervisor |
| `io.katacontainers.config.hypervisor.machine_type` | string | the type of machine being emulated by the hypervisor |
| `io.katacontainers.config.hypervisor.memory_offset` | uint64| the memory space used for `nvdimm` device by the hypervisor |
| `io.katacontainers.config.hypervisor.memory_slots` | uint32| the memory slots assigned to the VM by the hypervisor |
| `io.katacontainers.config.hypervisor.msize_9p` | uint32 | the `msize` for 9p shares |
| `io.katacontainers.config.hypervisor.path` | string | the hypervisor that will run the container VM. The path must be whitelisted in the runtime configuration's `valid_hypervisor_paths` parameter. |
| `io.katacontainers.config.hypervisor.pcie_root_port` | specify the number of PCIe Root Port devices. The PCIe Root Port device is used to hot-plug a PCIe device (QEMU) |
| `io.katacontainers.config.hypervisor.shared_fs` | string | the shared file system type, either `virtio-9p` or `virtio-fs` |
| `io.katacontainers.config.hypervisor.use_vsock` | `boolean` | specify use of `vsock` for agent communication |
| `io.katacontainers.config.hypervisor.vhost_user_store_path` (R) | `string` | specify the directory path where vhost-user devices related folders, sockets and device nodes should be (QEMU) |
| `io.katacontainers.config.hypervisor.virtio_fs_cache_size` | uint32 | virtio-fs DAX cache size in `MiB` |
| `io.katacontainers.config.hypervisor.virtio_fs_cache` | string | the cache mode for virtio-fs, valid values are `always`, `auto` and `never` |
| `io.katacontainers.config.hypervisor.virtio_fs_daemon` | string | virtio-fs `vhost-user` daemon path |
| `io.katacontainers.config.hypervisor.virtio_fs_extra_args` | string | extra options passed to `virtiofs` daemon. **Security warning:** enabling this annotation can be abused for malicious host-side behavior |
| `io.katacontainers.config.hypervisor.enable_guest_swap` | `boolean` | enable swap in the guest |
| `io.katacontainers.config.hypervisor.use_legacy_serial` | `boolean` | uses legacy serial device for guest's console (QEMU) |
| `io.katacontainers.config.hypervisor.default_gpus` | uint32 | the minimum number of GPUs required for the VM. Only used by remote hypervisor to help with instance selection |
| `io.katacontainers.config.hypervisor.default_gpu_model` | string | the GPU model required for the VM. Only used by remote hypervisor to help with instance selection |
| `io.katacontainers.config.hypervisor.block_device_num_queues` | `usize` | The number of queues to use for block devices (runtime-rs only) |
| `io.katacontainers.config.hypervisor.block_device_queue_size` | uint32 | The size of the of the queue to use for block devices (runtime-rs only) |

#### Guest CPU model

By default the guest CPU is `-cpu host`. Set `cpu_model` in the `[hypervisor.qemu]` section of the runtime-rs configuration, or with the `io.katacontainers.config.hypervisor.cpu_model` annotation, to use a named model instead. For example, `cpu_model = "EPYC-Milan-v2"` gives the guests of a mixed-generation fleet the same CPU model, regardless of the host they are scheduled on. The model is not validated: QEMU fails at launch if the host cannot provide it. Only the runtime-rs QEMU hypervisor uses the setting, the Go runtime and the other hypervisors ignore it.

Do not set `cpu_model` for Intel TDX. QEMU's TDX support rejects any CPU model other than `host`, so the TDX configuration files ship with an empty `cpu_model` and the guest fails to start if a named model is set, either in the configuration or with the annotation.

The `cpu_model` annotation is not in the default `enable_annotations` list and has to be allowed explicitly. For SEV-SNP the CPU model is part of the launch measurement, see [Guest CPU model and the launch measurement](how-to-run-kata-containers-with-SNP-VMs.md#guest-cpu-model-and-the-launch-measurement).

### Container Options

| Key | Value Type | Comments |
|-------| ----- | ----- |
| `io.katacontainers.container.resource.swappiness"` | `uint64` | specify the `Resources.Memory.Swappiness` |
| `io.katacontainers.container.resource.swap_in_bytes"` | `uint64` | specify the `Resources.Memory.Swap` |
| `io.katacontainers.container.guest_device_hardening_exemptions` | JSON array of strings | Restore legacy guest capability, mount and device handling for named containers |

### Guest device hardening exemptions

The runtime-rs templates set `guest_device_hardening = true` in `[agent.kata]`.
Both the configuration parser and agent default to `false` when omitted, so
existing custom configurations and Go runtime defaults retain legacy handling.
The [migration guide](../migrating-config-go-runtime-to-runtime-rs.md#guest-device-hardening)
describes delivery to the guest, including remotely provisioned guests.

To select legacy handling for individual containers, use a Pod annotation:

```yaml
metadata:
  annotations:
    io.katacontainers.container.guest_device_hardening_exemptions: '["my-container"]'
```

The value must be a JSON array of literal Kubernetes container names, each 1 to
63 lowercase letters, digits or hyphens, beginning and ending with a letter or
digit. Malformed JSON, non-string entries, empty names and wildcards fail
container creation, even when global hardening is off. An absent annotation or
an empty array exempts nothing.

Names match the containerd or CRI-O container-name OCI annotation exactly.
CRI-O also supplies the workload name through the Kubelet
`io.kubernetes.container.name` label copied into OCI annotations; this identity
is recognized when the container-name annotations are absent.
Unmatched names do not affect other containers; missing identity does not
grant an exemption. The Pod sandbox cannot be exempted by name. Configure the
container engine to forward the Pod annotation and container identity.
`kata-deploy` configures containerd to forward this exact Pod annotation by
default. CRI-O already copies ordinary Pod annotations into the container OCI
spec. Neither mechanism uses the hypervisor `enable_annotations` list. For other
deployments, see [containerd configuration](#containerd-configuration) or
[CRI-O configuration](#cri-o-configuration).

The decision is made before device and storage setup and retained for exec.
An exemption does not grant capabilities or devices absent from the OCI
configuration, remove existing mount flags, or bypass other OCI validation.
It is independent of `securityContext.privileged`. Sandbox-wide storage
protections are controlled by the global setting, not the exemption list.

> [!WARNING]
> **Authorize exemptions as security-sensitive requests**
>
> Anyone allowed to set this annotation can opt out of guest hardening
> without setting Kubernetes privileged mode. Restrict its use through
> admission controls. An exempt container can weaken isolation for other
> containers sharing the guest VM.
>
> Also restrict `io.katacontainers.config.hypervisor.kernel_params` and
> equivalent control over guest boot parameters or agent configuration.
> A later `agent.guest_device_hardening=false` kernel parameter overrides
> the runtime's configured value and disables hardening VM-wide, including
> the shared-storage protections. The exemption annotation is not the only
> way to disable hardening.
>
> Regenerate guest policy from the annotated workload. Generated policies
> require the exact authorized annotation value, even when runtime annotation
> patterns would otherwise allow it.

## containerd Configuration

For containerd, annotations specified in the pod spec are passed down to Kata
starting with version `1.3.0` of containerd. Additionally, extra configuration is
needed for containerd, by providing `pod_annotations` field and
`container_annotations` field in the containerd config
file.  The `pod_annotations` field and `container_annotations` field are two lists of
annotations that can be passed down to Kata as OCI annotations. They support golang match
patterns. Since annotations supported by Kata follow the pattern `io.katacontainers.*`,
the following configuration would work for passing annotations to Kata from containerd:

```
$ cat /etc/containerd/config
....

         [plugins."io.containerd.grpc.v1.cri".containerd.runtimes.kata]
           runtime_type = "io.containerd.kata.v2"
           pod_annotations = ["io.katacontainers.*"]
           container_annotations = ["io.katacontainers.*"]
....

```

Additional documentation on the above configuration can be found in the
[containerd docs](https://github.com/containerd/cri/blob/8d5a8355d07783ba2f8f451209f6bdcc7c412346/docs/config.md).

To forward only the guest device hardening exemption instead of every Kata
annotation, add its exact key to the runtime's existing `pod_annotations`
list. Use the plugin ID that matches the containerd configuration version.

For config version 2:

```toml
[plugins."io.containerd.grpc.v1.cri".containerd.runtimes.kata]
  pod_annotations = ["io.katacontainers.container.guest_device_hardening_exemptions"]
```

For config version 3:

```toml
[plugins."io.containerd.cri.v1.runtime".containerd.runtimes.kata]
  pod_annotations = ["io.katacontainers.container.guest_device_hardening_exemptions"]
```

## CRI-O Configuration

CRI-O copies ordinary Pod annotations, including the guest device hardening
exemption, into the container OCI spec without an additional allowlist entry.
Do not add Kata annotation keys to CRI-O's `allowed_annotations`: that list is
for recognized CRI-O-specific annotations, and an invalid key can cause CRI-O
to reject the runtime handler.

## Example

As mentioned above, not all containers need the same modules, therefore using
the configuration file for specifying the list of kernel modules per POD can
be a pain. Unlike the configuration file, annotations provide a way to specify
custom configurations per POD.

The list of kernel modules and parameters can be set using the annotation
`io.katacontainers.config.agent.kernel_modules` as a semicolon separated
list, where the first word of each element is considered as the module name and
the rest as its parameters.

Also users might want to enable guest `seccomp` to provide better isolation with a
little performance sacrifice. The annotation
`io.katacontainers.config.runtime.disable_guest_seccomp` can used for such purpose.

In the following example two PODs are created, but the kernel modules `e1000e`
and `i915` are inserted only in the POD `pod1`. Also guest `seccomp` is only enabled
in the POD `pod2`.

```yaml
apiVersion: v1
kind: Pod
metadata:
  name: pod1
  annotations:
    io.katacontainers.config.agent.kernel_modules: "e1000e EEE=1; i915"
spec:
  runtimeClassName: kata
  containers:
  - name: c1
    image: busybox
    command:
      - sh
    stdin: true
    tty: true

---
apiVersion: v1
kind: Pod
metadata:
  name: pod2
  annotations:
    io.katacontainers.config.runtime.disable_guest_seccomp: "false"
spec:
  runtimeClassName: kata
  containers:
  - name: c2
    image: busybox
    command:
      - sh
    stdin: true
    tty: true
```

## Restricted annotations

Some annotations are _restricted_, meaning that the configuration file specifies
the acceptable values. Currently, only hypervisor annotations are restricted,
for security reason, with the intent to control which binaries the Kata
Containers runtime will launch on your behalf.

The configuration file validates the annotation _name_ as well as the annotation
_value_.

The acceptable annotation names are defined by the `enable_annotations` entry in
the configuration file.

For restricted annotations, an additional configuration entry provides a list of
acceptable values. Since most restricted annotations are intended to control
which binaries the runtime can execute, the valid value is generally provided by
a shell pattern, as defined by `glob(3)`. The table below provides the name of
the configuration entry:

| Key | Config file entry | Comments |
|-------| ----- | ----- |
| `entropy_source` | `valid_entropy_sources` | Valid entropy sources, e.g. `/dev/random` |
| `jailer_path`  | `valid_jailer_paths`| Valid paths for the jailer constraining the container VM (Firecracker) |
| `path`  | `valid_hypervisor_paths` | Valid hypervisors to run the container VM |
| `vhost_user_store_path`  | `valid_vhost_user_store_paths` | Valid paths for vhost-user related files|
| `virtio_fs_daemon`  | `valid_virtio_fs_daemon_paths` | Valid paths for the `virtiofsd` daemon |
