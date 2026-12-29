# NVIDIA HGX fabric partitions and Kata

On an NVIDIA HGX system the GPUs are connected to each other over NVLink through NVSwitches. In NVIDIA's shared NVSwitch virtualization model the VM of a tenant receives only GPUs. A Service VM manages the NVSwitches. NVIDIA's [HGX Shared NVSwitch GPU Passthrough Virtualization Integration Guide](https://docs.nvidia.com/hgx-platforms/shared-nvswitch-gpu-passthrough-virtualization-integration-guide.pdf) (HGX integration guide) states in section 1.2 that the activation of a *partition* programs the NVSwitches "to allow NVLink communication among only the GPUs within the partition". The partition is therefore the isolation boundary between tenants.

[Enabling NVIDIA GPU workloads using GPU passthrough with Kata Containers](NVIDIA-GPU-passthrough-and-Kata-QEMU.md) (the GPU passthrough page) deploys the GPU stack with [KRAB](https://github.com/kata-containers/krab), the Kata Reference Architecture Builder. KRAB installs kata-deploy, kata-device-provisioner, kata-device-plugin and Node Feature Discovery (NFD). For an eligible HGX profile KRAB also deploys the Fabric Manager Service VM. This page does not repeat that deployment. It describes the trust model, the resources of a node and the operation of the partitions on that deployment.

| Topic | Described in |
| --- | --- |
| Installation | [Deploy the GPU stack with KRAB](NVIDIA-GPU-passthrough-and-Kata-QEMU.md#deploy-the-gpu-stack-with-krab) |
| Checks after the installation | [Cluster validation and preparation](NVIDIA-GPU-passthrough-and-Kata-QEMU.md#cluster-validation-and-preparation) |
| Resource request and size of a tenant pod | [Use multi-GPU passthrough](NVIDIA-GPU-passthrough-and-Kata-QEMU.md#use-multi-gpu-passthrough) |
| Service VM settings of the KRAB chart | [NVLink fabric partitions](https://github.com/kata-containers/krab/blob/main/charts/krab/README.md#nvlink-fabric-partitions) in the KRAB chart guide |

KRAB runs the Service VM as a Kata pod on the node ([Service VM](#service-vm)). An operator can run the Service VM in another way. On a KRAB deployment the Service VM and the tenant VMs use the same Kata Containers installation on the node. A change to that installation affects both ([Service VM lifetime](#service-vm-lifetime)).

This page uses these terms:

- **Fabric Manager**: the NVIDIA service that configures NVLink. Its API lists, activates and deactivates partitions.
- **Partition**: a set of GPUs that Fabric Manager lists under an ID. The GPUs of an active partition communicate over NVLink.
- **Tenant pod**: a Kata pod that requests the GPUs of one partition. Its VM is a tenant VM. A tenant VM must receive all GPUs of exactly one active partition.
- **Fabric functions**: the PCI functions through which Fabric Manager manages the NVSwitches. On HGX Hx00 they are the NVSwitch PCI devices. On HGX Bx00 and HGX Rx00 they are the physical functions of a management ConnectX device.
- **Fabric resource**: `nvidia.com/nvswitch-fabric`. It contains all fabric functions of a node as one device.
- **Service VM** and **Service VM pod**: the Service VM is the VM that is assigned the fabric functions. Fabric Manager runs in it. A node has one Service VM. The Service VM pod is the Kata pod whose VM is the Service VM. It requests the fabric resource.
- **The plugin** and **the provisioner**: [kata-device-plugin](https://github.com/kata-containers/kata-device-plugin) and [kata-device-provisioner](https://github.com/kata-containers/kata-device-provisioner). [Device provisioning and allocation](NVIDIA-GPU-passthrough-and-Kata-QEMU.md#device-provisioning-and-allocation) describes both.
- **[NVRC](https://github.com/NVIDIA/nvrc)**: the init process of the NVIDIA guest image. In a VM with fabric functions and no GPU it starts Fabric Manager with `FABRIC_MODE=1`. That value selects the shared NVSwitch virtualization model. In a VM with a management ConnectX device it also starts the NVLink Subnet Manager (NVLSM).
- **[fmclient](https://github.com/kata-containers/kata-device-plugin/blob/main/crates/fmclient/README.md)**: a command-line client for Fabric Manager. It runs in the container of the Service VM pod.
- **View**: the data that fmclient sends to the plugin. It contains the partition lists of Fabric Manager and a unit. The unit is `partition` or `gpu` ([What the node advertises](#what-the-node-advertises)). fmclient publishes the view after each partition change. `fmclient --publish` publishes the view without a partition change.
- **Fabric owner**: the party that is allowed to request the fabric resource. It is the infrastructure provider. On a node dedicated to one tenant it can be that tenant.

## Trust model

The fabric owner namespace is the namespace of the KRAB release. The GPU passthrough page sets that namespace to `kata-system`. The Service VM pod runs in it. Fabric Manager listens only on the loopback interface of the Service VM. The fabric owner changes partitions in two ways. The first way is an fmclient call through `kubectl exec` in the container of the Service VM pod. The second way is a change of the partition layout of the KRAB release ([Changing the layout](#changing-the-layout)). Kubernetes RBAC on `pods/exec`, on pods and on DaemonSets in that namespace therefore limits partition changes to the fabric owner.

The kubelet does not pass the pod identity to a device plugin. The plugin has no access to the Kubernetes API. The plugin therefore cannot limit the fabric resource to the pods of one namespace. Two `ValidatingAdmissionPolicy` objects limit the fabric resource and the RuntimeClass of the Service VM to the fabric owner namespace:

- The kata-device-plugin chart installs a policy that denies a pod that requests `nvidia.com/nvswitch-fabric` outside the namespaces in the chart value `fabricOwnerNamespaces`. The values that KRAB generates set that list to the release namespace. With an empty list the chart installs no policy.
- The KRAB chart installs a policy that denies a pod with the RuntimeClass `<release>-fabric` outside the release namespace. `<release>` is the name of the KRAB release. The default name is `krab`.

!!! warning "Only the fabric owner may request the fabric resource"
    A pod with the fabric resource can put the GPUs of two tenants into one partition. The policy of the kata-device-plugin chart applies to the whole cluster. A pod in a namespace of the list can request the fabric resource of every node. Keep the namespace of every party that is not a fabric owner out of `fabricOwnerNamespaces`. Do not grant another party `pods/exec` or any other verb in a fabric owner namespace.

## Requirements

- The [requirements](NVIDIA-GPU-passthrough-and-Kata-QEMU.md#requirements) of the GPU passthrough page.
- Kata Containers 4.5.0 or newer.
- A KRAB profile with the Fabric Manager Service VM enabled. [Use multi-GPU passthrough](NVIDIA-GPU-passthrough-and-Kata-QEMU.md#use-multi-gpu-passthrough) names the profiles for which KRAB enables it by default.
- `mkfs.erofs` from `erofs-utils` 1.8.2 or newer on each node with a Service VM ([nodeBinaries](../helm-configuration.md#nodebinaries)). The KRAB setting **Install EROFS utilities** in **Advanced settings** installs it. That setting is off by default.
- No Fabric Manager service runs on the host. No host driver is bound to a fabric function. The provisioner exits with an error for a fabric function that is bound to another driver ([What it does](https://github.com/kata-containers/kata-device-provisioner#what-it-does)).

The commands on this page are for a KRAB deployment in the namespace `kata-system`. The components can also be installed without KRAB. The deployment instructions of [kata-device-provisioner](https://github.com/kata-containers/kata-device-provisioner#deploying-it), [kata-device-plugin](https://github.com/kata-containers/kata-device-plugin#deploying) and [kata-deploy](https://github.com/kata-containers/kata-containers/blob/main/tools/packaging/kata-deploy/helm-chart/README.md) describe that installation.

## Components

```mermaid
flowchart LR
    prov[kata-device-provisioner Job] -->|binds to vfio-pci| gpus[GPUs]
    prov -->|binds to vfio-pci| fabric[Fabric functions]
    fabric -->|assigned to| svm[Service VM with Fabric Manager]
    owner([Fabric owner]) -->|kubectl exec| fmc[fmclient in the Service VM pod]
    hook([postStart hook]) -->|at each container start| fmc
    fmc -->|Fabric Manager API on loopback| svm
    fmc -->|publishes the view| plugin[kata-device-plugin]
    plugin -->|advertises partitions| kubelet
    kubelet -->|allocates one partition| tenant[Tenant pod]
    gpus -->|GPUs of one partition| tenant
    tenant -->|NVLink requests| svm
```

## Service VM

KRAB deploys the Service VM as the DaemonSet `<release>-fabric` in the release namespace. The DaemonSet runs one Service VM pod on each node with the label `kata.feature.node.kubernetes.io/managed-fabric=true`. The provisioner publishes that label through NFD after a run that bound the fabric functions. The pod has the RuntimeClass `<release>-fabric`. KRAB creates that RuntimeClass with a runtime-rs handler. The pod has one container, `fmclient`, with the image `ghcr.io/kata-containers/krab-fmclient`. The image contains `/usr/local/bin/fmclient` and no shell. Its entrypoint `/pause` keeps the container running.

The container has a `postStart` hook. At each start of the container the hook runs `/usr/local/bin/fmclient --publish --unit=partition --activate-layout <layout>`. `<layout>` is the chart value `fabricService.partitionLayout`. The default is `8`, one partition with all eight GPUs. The command keeps each active partition that fits the layout. It activates the missing partitions. It then publishes the view. It does not deactivate a partition that was active before the command. It fails when an active partition does not fit the layout ([Troubleshooting](#troubleshooting)).

The update strategy of the DaemonSet is `OnDelete`. A chart upgrade therefore does not replace a running Service VM pod. This command prints the name of the Service VM pod of the node `<node>`:

```bash
kubectl -n kata-system get pods -l app.kubernetes.io/name=<release>-fabric \
  --field-selector spec.nodeName=<node> -o name
```

The output has the form `pod/<release>-fabric-<suffix>`. `<service-vm-pod>` stands for that output in every later command. The name changes when the DaemonSet creates a new pod. Run the command again after each replacement of the Service VM pod. This command prints the partition list of Fabric Manager:

```bash
kubectl -n kata-system exec <service-vm-pod> -- /usr/local/bin/fmclient -l
```

The list starts with the line `Partitions (<n> supported, max <m>):`. The columns `ID`, `Active`, `GPUs` and `GPU IDs` show the ID, the state, the size and the member GPUs of each partition ([example](https://github.com/kata-containers/kata-device-plugin/blob/main/crates/fmclient/README.md#examples)). When Fabric Manager is not reachable, the command prints `fmclient: waiting for Fabric Manager...`. It retries the connection for 30 seconds. It then exits with an error. In the rest of this page `fmclient <flags>` is short for `kubectl -n kata-system exec <service-vm-pod> -- /usr/local/bin/fmclient <flags>`.

This DaemonSet is one way to run a Service VM. Any Kata pod that requests `nvidia.com/nvswitch-fabric` with a guest that runs Fabric Manager is a Service VM pod. The chart values `fabricService.runtimeClassName` and `fabricService.image` replace the RuntimeClass and the image of the DaemonSet. With `fabricService.runtimeClassName` set, KRAB creates neither the RuntimeClass `<release>-fabric` nor its admission policy.

## What the node advertises

The resources that a node advertises depend on the binding of the fabric functions and on the view. The hook of the Service VM pod publishes the unit `partition`. The table shows the resource names for the kata-device-plugin chart value `resourceNaming: alias`. KRAB sets that value.

| Fabric functions | View | Node advertises |
| --- | --- | --- |
| none, or not all bound to `vfio-pci` | none | `nvidia.com/gpu`: one device per bound GPU |
| all bound to `vfio-pci` | none | `nvidia.com/nvswitch-fabric: 1` and no GPU |
| any | unit `partition` | `nvidia.com/nvlink-<k>gpu`: one device per active partition of k GPUs, for k of 2 or more. `nvidia.com/gpu`: one device per active partition of one GPU. |
| any | unit `gpu` | `nvidia.com/gpu`: one device per bound GPU, inside or outside an active partition |

With all fabric functions bound, a node of the last two rows also advertises `nvidia.com/nvswitch-fabric: 1`. On a node with all fabric functions bound and no view, no tenant pod can be scheduled. The plugin then logs the warning `fabric is bound and no partition view is published, advertising no GPU`. That state ends when the hook of the Service VM pod publishes a view.

The plugin advertises an active partition as `Healthy` when all four of these conditions are true:

- Fabric Manager lists the partition as supported.
- No other active partition contains one of its GPUs.
- Every member GPU is bound to `vfio-pci` on the node.
- Every member GPU has a label in `/sys/bus/pci/devices/<address>/label` that names its module slot.

The plugin does not advertise an active partition when none of its member GPUs is bound and labeled on the node. The plugin advertises every other active partition that fails a condition as `Unhealthy`. The node capacity includes an `Unhealthy` device. The allocatable count does not include it.

!!! warning "The gpu unit does not separate tenants"
    With the unit `gpu` the GPUs of two pods can communicate over NVLink inside one active partition. Use the unit `gpu` only on a node where all pods belong to one tenant. `fmclient --publish --unit=gpu` publishes that unit. Every later fmclient call that publishes without `--unit=gpu` publishes the unit `partition` again. The hook is such a call. On a node with the unit `gpu`, add `--unit=gpu` to each `fmclient -a` call and each `fmclient -d` call.

## Operating

### Start and stop order

The start needs no command. The Service VM pod starts on a node after the provisioner Job and the kata-deploy Job of that node have completed. The hook activates the layout. It then publishes the view. The plugin updates the advertised resources every 5 seconds. Create tenant pods after this command prints the partition resources of the layout:

```bash
kubectl get node <node> -o jsonpath='{.status.allocatable}' | tr ',' '\n' | grep nvidia.com
```

This command is the allocatable check. With the default layout the output contains `"nvidia.com/nvlink-8gpu":"1"`. A tenant pod uses a runtime-rs NVIDIA GPU RuntimeClass, for example `kata-qemu-nvidia-gpu-runtime-rs`. The class has to match the GPU mode and the CPU TEE of the node ([Transition between CC and non-CC mode](NVIDIA-GPU-passthrough-and-Kata-QEMU.md#transition-between-cc-and-non-cc-mode)).

Apply the stop order before each of these events: a replacement of the Service VM pod, a change of the Kata Containers installation, a shutdown of the node. The event table of [Service VM lifetime](#service-vm-lifetime) lists the upgrades of the KRAB release that need the stop order. The stop order has three steps:

1. Run `kubectl cordon <node>`. A cordoned node receives no new tenant pod. It still receives the Service VM pod of the DaemonSet.
2. Run `kubectl get pods --all-namespaces --field-selector spec.nodeName=<node> -o 'custom-columns=NAMESPACE:.metadata.namespace,NAME:.metadata.name,LIMITS:.spec.containers[*].resources.limits'`. A tenant pod has `nvidia.com/gpu` or a resource `nvidia.com/nvlink-<k>gpu` in the column `LIMITS`. Delete every tenant pod with `kubectl -n <namespace> delete pod <tenant-pod>`.
3. For each active partition in the list of `fmclient -l`, run `fmclient -d <id>`. `<id>` is the ID of the partition.

This page also uses these three procedures:

- **Replacement of the Service VM pod**: run `kubectl -n kata-system delete <service-vm-pod>`. The DaemonSet creates a new pod under a new name.
- **Start after a stop order**: on a node that keeps running, replace the Service VM pod. Run `kubectl uncordon <node>` after the allocatable check prints the partition resources of the layout.
- **Recovery order**: apply steps 1 and 2 of the stop order. Then replace the Service VM pod. The node advertises the partitions of the stored view until the kubelet allocates the fabric resource to the new pod. Wait until `fmclient -l` in the new pod lists the partitions of the layout as active. Run `kubectl uncordon <node>` after the allocatable check prints the partition resources of the layout. Apply the recovery order when `fmclient -l` exits with an error.

### Service VM lifetime

!!! warning "Keep the Service VM running while a partition is active"
    Keep the Service VM and Fabric Manager in it running for as long as a partition is active. A Service VM pod in the Running state does not show that Fabric Manager runs. The `fmclient -l` command of [Service VM](#service-vm) exits with an error when Fabric Manager is not reachable.

The [Fabric Manager User Guide](https://docs.nvidia.com/datacenter/tesla/fabric-manager-user-guide/index.html) writes "guest VM" for a tenant VM and "FM" for Fabric Manager. A deleted Service VM pod is a Service VM shutdown in the terms of the guide. A new Service VM pod is a Service VM restart. A new VM for the same pod is also a Service VM restart, for example after a QEMU exit. The guide states for each event:

- **Service VM that runs permanently**: the [shared NVSwitch virtualization model](https://docs.nvidia.com/datacenter/tesla/fabric-manager-user-guide/index.html#shared-nvswitch-virtualization-model) manages the switches "from a Service VM that permanently runs". For NVIDIA HGX H100, NVIDIA HGX H800 and later systems the guide states that "GPUs in the guest VM communicate over NVLink by transmitting specialized packets to the FM that runs on the service VM" ([Guest VM to Service VM Interaction](https://docs.nvidia.com/datacenter/tesla/fabric-manager-user-guide/index.html#guest-vm-to-service-vm-interaction)).
- **[Service VM shutdown](https://docs.nvidia.com/datacenter/tesla/fabric-manager-user-guide/index.html#shutting-down-the-service-virtual-machine)**: "Currently activated VM partitions will not be affected as part of service VM shutdown because the NVSwitch configuration is preserved." After the shutdown "there will be no active error monitoring and corresponding remediation". The guide adds: "Do not leave the guest VMs in this state for a longer period."
- **Service VM shutdown with a Secondary Bus Reset of the NVSwitch devices**: "the activated partitions will be affected".
- **Function Level Reset (FLR) of a Limited physical function (Limited PF) of the management ConnectX device on HGX Bx00**: "Resetting this PF with FLR also resets the corresponding NVSwitch device" ([NVIDIA HGX B200/B300 GPU Baseboard](https://docs.nvidia.com/datacenter/tesla/fabric-manager-user-guide/index.html#nvidia-hgx-b200-b300-gpu-baseboard)).
- **[Service VM restart](https://docs.nvidia.com/datacenter/tesla/fabric-manager-user-guide/index.html#restarting-the-service-virtual-machine)**: "The NVSwitch kernel software stack is loaded and initializes the NVSwitches and GPUs as part of the service VM booting, so restarting the service VM will affect currently activated GPU partitions."
- **[Service VM kernel crash](https://docs.nvidia.com/datacenter/tesla/fabric-manager-user-guide/index.html#handling-a-service-virtual-machine-crash)**: "the remaining activated guest VMs will continue as expected, but the VM partition activation and deactivation life cycle will be affected. To recover from this state, you must restart or boot the service VM."
- **[Stopped Fabric Manager service](https://docs.nvidia.com/datacenter/tesla/fabric-manager-user-guide/index.html#stopping-fabric-manager)**: "Stopping nvidia-fabricmanager service will result in fabric state loss. After starting nvidia-fabricmanager service again, to recover from fabric state loss or fabric state out of sync errors, GPU reset is needed for all GPUs in the NVLink fabric."

The plugin stores a view only from a publish with the current token. Each time the kubelet allocates the fabric resource, the plugin deletes the stored view. The plugin then creates a new token. The plugin passes the token and its endpoint to fmclient in the environment variables `KATA_FABRIC_VIEW_TOKEN` and `KATA_FABRIC_VIEW_ENDPOINT` of the container of the Service VM pod. The plugin keeps the token and the view across a restart of the plugin pod. A node reboot deletes both.

| Event | Stored view and node resources | Action |
| --- | --- | --- |
| Fabric Manager exits in a running Service VM. NVRC does not start it again. | The plugin keeps the view. No component reports the exit to the plugin. The node advertises the partitions of the stored view. | Apply the [recovery order](#start-and-stop-order). |
| The `fmclient` container restarts in the same pod | The hook runs again. It publishes the view of the layout. | None. Fabric Manager runs in the Service VM, outside the container. |
| A new Service VM starts for the same pod, for example after a QEMU exit | No component reports the new VM to the plugin. The hook of the new container activates the layout. It then publishes the view. | Run `kubectl cordon <node>`. Delete the tenant pods of the node. Run `kubectl uncordon <node>` after `fmclient -l` lists the partitions of the layout as active. |
| The Service VM pod is deleted | The plugin keeps the view until the kubelet allocates the fabric resource to the new pod of the DaemonSet. The node then advertises the fabric resource and no GPU until the hook of the new pod publishes. | Apply the [stop order](#start-and-stop-order) before the deletion. After a deletion without it, apply the action of the previous row. |
| The KRAB release is upgraded | The plugin keeps the view. The upgrade does not replace the Service VM pod. The upgrade runs the provisioner Job and the kata-deploy Job again. The provisioner changes nothing on a node in the desired state. | None for an upgrade that changes only the image of the Service VM. The running Service VM pod keeps the previous image until its replacement. For a layout change, see [Changing the layout](#changing-the-layout). For every other upgrade, apply the stop order before the upgrade. |
| containerd restarts. kata-deploy restarts containerd when an installation or an upgrade changes the containerd configuration. | The plugin keeps the view. No component reports the restart to the plugin. | Apply the stop order before the installation or the upgrade. After the installation or the upgrade, apply the procedure "Start after a stop order". After a restart without the stop order, run `fmclient -l`. Apply the [recovery order](#start-and-stop-order) when the command exits with an error. Apply it also when a partition of the layout is not listed as active. |
| The node reboots | The plugin has a new token and no view. The node advertises the fabric resource and no GPU until a Service VM pod publishes. The KRAB chart guide states that each Service VM applies the layout at its start, "including after a node reboot". | Run the allocatable check of [Start and stop order](#start-and-stop-order). After the check prints the partition resources of the layout, run `kubectl uncordon <node>` on a node that the stop order cordoned. For a node without partition resources, see the row `fabric view token wrong` in [Troubleshooting](#troubleshooting). |

### Between two tenant pods

The plugin does not deactivate a partition. An active partition stays allocatable after its tenant pod is deleted. The [HGX integration guide](https://docs.nvidia.com/hgx-platforms/shared-nvswitch-gpu-passthrough-virtualization-integration-guide.pdf) states in section 1.2 that the admin user "needs to deactivate a GPU partition after shutting down or destroying the tenant VM". It also states that the admin user "needs to activate a GPU partition before passing through the GPUs within the partition to a tenant VM".

`<id>` is the ID of the partition of the tenant pod. The resource name of the pod states the size of that partition. On a node with one active partition of that size in the list of `fmclient -l`, that partition is the partition of the pod. On a node with several active partitions of that size, delete every tenant pod of that size. Then run both fmclient commands for each of those partitions.

Run `kubectl cordon <node>` before the deletion of a tenant pod. After the deletion, run `fmclient -d <id>`. Before the next tenant pod is created, run `fmclient -a <id>`. Then run `kubectl uncordon <node>`. Each of the two fmclient commands ends with a line that starts with `fmclient: published to http://<node-address>:9877/: unit partition, active partitions (id x gpus):`. After `fmclient -a <id>` that line lists the partition as `<id>x<n>`. `<n>` is the number of its GPUs.

### Changing the layout

The layout is the chart value `fabricService.partitionLayout` of the KRAB release. The values are `8`, `4,4`, `4,2,2`, `2,2,2,2` and `1,1,1,1,1,1,1,1`. Each number is the GPU count of one partition. Every Service VM of the release applies the same layout at its start. These steps change the layout:

1. On each node with a Service VM pod of the release, apply the [stop order](#start-and-stop-order). The hook does not deactivate a partition of the previous layout.
2. Run `krab edit --config krab.yaml`. Open **Advanced settings**. Set **NVLink layout**. Save the configuration.
3. Run the four commands that follow `krab edit` in [Transition between CC and non-CC mode](NVIDIA-GPU-passthrough-and-Kata-QEMU.md#transition-between-cc-and-non-cc-mode). The last command upgrades the release.
4. On each of those nodes, replace the Service VM pod with the command of [Start and stop order](#start-and-stop-order). The hook of the new pod activates the new layout.
5. Run the allocatable check of that section. With the layout `4,2,2` the output contains `"nvidia.com/nvlink-4gpu":"1"` and `"nvidia.com/nvlink-2gpu":"2"`. The output can contain a resource name of the previous layout with the value 0. Then run `kubectl uncordon <node>`.

Change the sizes of the active partitions only through the layout of the release. The hook fails at the next start of the container when an active partition does not fit the layout ([Service VM](#service-vm)). Fabric Manager rejects the activation of a partition that shares a GPU with an active partition. fmclient then exits with the error `resource is in use`. Before a manual `fmclient -a <id>` call, deactivate every active partition that shares a GPU with that partition. The column `GPU IDs` of `fmclient -l` shows the member GPUs.

Delete a tenant pod before the deactivation of its partition. The Fabric Manager User Guide states that a deactivation disables "the corresponding NVSwitch routing and GPU access" ([Software Stack](https://docs.nvidia.com/datacenter/tesla/fabric-manager-user-guide/index.html#software-stack)). Delete a tenant pod also before the activation of another partition with one of its GPUs. The device plugin API has no call that reports a released device. The plugin therefore advertises each newly activated partition as `Healthy`. A running pod can still have one of the GPUs of that partition. A pod scheduled on that partition then fails to start.

## Troubleshooting

The first command below prints the plugin log. The second command prints the state and the events of the Service VM pod.

```bash
kubectl -n kata-system logs -l app.kubernetes.io/name=kata-device-plugin --tail=-1 --prefix
kubectl -n kata-system describe <service-vm-pod>
```

After a failed hook the pod has an event with the reason `FailedPostStartHook` and the text `PostStartHook failed`. The event does not contain the error text of fmclient. The kubelet writes that text to its log on the node. On a node with the systemd unit `kubelet`, `journalctl -u kubelet` prints that log. The log entry starts with a line that contains `Failed to execute PostStartHook`. With the default text format of the kubelet log, the error text of fmclient is in the lines after that line. The rows with `Kubelet log` in the first column refer to that text. The kubelet stops the container after a failed hook. It then starts the container again.

The shim copies the guest console of the Service VM to the journal of the node only with `enable_debug = true` in the section `[hypervisor.qemu]` of the runtime configuration. A drop-in file on the node sets that key for the handler of the Service VM ([Drop-in Files](../runtime-configuration.md#drop-in-files)). With the default installation prefix, the drop-in directory of that handler is `/opt/kata/share/defaults/kata-containers/custom-runtimes/kata-qemu-nvidia-fabric-runtime-rs/config.d`. The handlers of the tenant RuntimeClasses do not read that directory. For a Service VM pod created after that change, `journalctl -t kata` on the node prints each console line after the text `vm console:`.

| Where | Line or symptom | Meaning and action |
| --- | --- | --- |
| Plugin log | `NVSwitch fabric is not completely bound, advertising none` with a `missing` field | The fabric functions in the `missing` field are not bound to `vfio-pci`. Check the provisioner Job of the node ([Cluster validation and preparation](NVIDIA-GPU-passthrough-and-Kata-QEMU.md#cluster-validation-and-preparation)). |
| Provisioner Job log | `held by <driver>; stop its host services and unbind it before provisioning` | The line starts with `Error:`. The PCI address after that text is the address of a device that the provisioner binds. The driver `<driver>` is bound to that device. On the node, stop the host service that uses the device. Then unbind the device from `<driver>`. [Look at the node first](https://github.com/kata-containers/kata-device-provisioner/blob/main/deploy/helm/kata-device-provisioner/profiles/README.md#look-at-the-node-first) has the command that prints the driver of each device and the fabric functions. |
| Plugin log | `fabric is bound and no partition view is published, advertising no GPU` | The plugin has no stored view. No Service VM pod has published since the last allocation of the fabric resource or since the start of the node. Check the state and the events of the Service VM pod of the node. For the event `FailedPostStartHook`, see the rows with `Kubelet log` in the first column. |
| Plugin log | `active partitions that are not allocatable` with the entry `<id>: Unhealthy, <reason>` or `<id>: no member bound here, not advertised` | Compare the reason with the `Healthy` conditions in [What the node advertises](#what-the-node-advertises). For `no member bound here`, check the binding of the GPUs ([Cluster validation and preparation](NVIDIA-GPU-passthrough-and-Kata-QEMU.md#cluster-validation-and-preparation)). |
| DaemonSet `<release>-fabric` | A node has no Service VM pod | The DaemonSet selects nodes with the label `kata.feature.node.kubernetes.io/managed-fabric=true`. Check the labels with `kubectl get node <node> --show-labels`. Check the provisioner Job of the node. |
| Events of the DaemonSet, printed by `kubectl -n kata-system describe ds <release>-fabric` | `nvidia.com/nvswitch-fabric may only be requested from a fabric owner namespace` | The release namespace is not in the list `kata-device-plugin.fabricOwnerNamespaces` of the KRAB values. Add the namespace to that list. |
| Creation of a pod outside the release namespace | `The fabric RuntimeClass is reserved for the fabric owner namespace.` | The pod names the RuntimeClass `<release>-fabric`. A tenant pod uses a GPU RuntimeClass ([Start and stop order](#start-and-stop-order)). |
| Service VM pod | The pod is Pending with an insufficient `nvidia.com/nvswitch-fabric` in the events | Another pod of the node has the fabric resource. The pod list of the [stop order](#start-and-stop-order) shows `nvidia.com/nvswitch-fabric` in the column `LIMITS` of that pod. The other cause is a node that does not advertise the resource. For that cause, see the first row. |
| Service VM pod | The pod is Pending with a node selector mismatch in the events | The RuntimeClass `<release>-fabric` also selects nodes with the labels `kubernetes.io/arch=amd64`, `katacontainers.io/kata-runtime=true` and `kata-deploy.katacontainers.io/default=true`. kata-deploy sets the last two labels. Check the labels with `kubectl get node <node> --show-labels`. Check the kata-deploy Job of the node ([Cluster validation and preparation](NVIDIA-GPU-passthrough-and-Kata-QEMU.md#cluster-validation-and-preparation)). |
| Service VM pod | The pod does not reach the Running state | NVRC starts Fabric Manager before the Kata agent. NVRC powers the VM off when Fabric Manager or NVLSM exits with an error during the start. NVRC also powers the VM off when Fabric Manager does not report ready within 120 seconds. Before the power off NVRC writes a line that starts with `NVRC panic:` to the guest console. The paragraph above the table states how to read the guest console. |
| Kubelet log | `active partition <id> conflicts with the requested layout` | The active partition `<id>` does not fit the layout. Apply the [recovery order](#start-and-stop-order). |
| Kubelet log | `no supported disjoint partitions match layout` | Fabric Manager lists no set of supported partitions that completes the layout on this node. Apply the [recovery order](#start-and-stop-order). When the hook then fails again with this error, select another layout ([Changing the layout](#changing-the-layout)). An fmclient call through `kubectl exec` fails while the container is stopped. On this node, the stop order of that procedure therefore ends after step 2. |
| Kubelet log | `cannot activate fabric partition <id>:` | Fabric Manager rejected the activation. The text after the ID is the error of Fabric Manager. fmclient then deactivates the partitions that it activated in that run. The text `rollback could not deactivate fabric partition <id>` in the same line names a partition that is still active. Apply the [recovery order](#start-and-stop-order) when the hook fails at each start of the container. |
| Kubelet log, or an fmclient call | `fabric view token wrong` | The token in the container is not the current token of the plugin. Fabric Manager has applied the partition change of the call. Apply the [recovery order](#start-and-stop-order). The kubelet allocates the fabric resource to the new pod. The new pod receives the current token. |
| fmclient `-a` or `-d` call | The call exits with an error that contains `publish to`. The error does not contain `fabric view token wrong`. | Fabric Manager has applied the change. The node still advertises the previous view. Run `fmclient --publish` until it exits with status 0. |
| fmclient `-a` call | `resource is in use` | The partition is active, or it shares a GPU with an active partition ([Changing the layout](#changing-the-layout)). |
| Tenant pod | `nvidia-smi -q` shows a `Fabric` state other than `Completed` | The GPU has not registered with the NVLink fabric ([Fabric Manager User Guide](https://docs.nvidia.com/datacenter/tesla/fabric-manager-user-guide/index.html#initializing-nvswitch-and-nvlink)). Run `fmclient -l`. If a partition of the layout is not listed as active, apply the [recovery order](#start-and-stop-order). If every partition of the layout is listed as active, check the NVRC version. NVRC 0.1.10 fixes a stall of Fabric Manager in the Service VM on HGX Rx00. With an older NVRC the tenant GPUs stay in the state `In Progress`. The NVRC version of a Kata Containers release is the key `externals.nvrc.version` of its `versions.yaml`. |
