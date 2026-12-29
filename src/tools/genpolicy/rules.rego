# Copyright (c) 2023 Microsoft Corporation
#
# SPDX-License-Identifier: Apache-2.0
#
package agent_policy

# Not required for rego v1. regorus still defaults to v0, so keep it for now.
import future.keywords.in
import future.keywords.every
import future.keywords.if

# GetDiagnosticDataRequest is not supported yet when using the CoCo policy unless enabled in policy_data.request_defaults.
default GetDiagnosticDataRequest := false

# Default values, returned by OPA when rules cannot be evaluated to true.
default AddARPNeighborsRequest := false
default AddSwapPathRequest := false
default AddSwapRequest := false
default CloseStdinRequest := false
default CopyFileRequest := false
default CreateContainerRequest := false
default CreateSandboxRequest := false
default DestroySandboxRequest := true
default ExecProcessRequest := false
default GetIPTablesRequest := false
default GetMetricsRequest := false
default GetOOMEventRequest := true
default GuestDetailsRequest := true
default ListInterfacesRequest := false
default ListRoutesRequest := false
default MemAgentCompactConfig := false
default MemAgentMemcgConfig := false
default MemHotplugByProbeRequest := false
default OnlineCPUMemRequest := true
default PauseContainerRequest := false
default ReadStreamRequest := false
default RemoveContainerRequest := false
default RemoveStaleVirtiofsShareMountsRequest := true
default ReseedRandomDevRequest := false
default ResizeVolumeRequest := false
default ResumeContainerRequest := false
default SetGuestDateTimeRequest := false
default SetIPTablesRequest := false
default SetPolicyRequest := false
default SetSandboxHostsRequest := false
default SignalProcessRequest := true
default StartContainerRequest := true
default StartTracingRequest := false
default StatsContainerRequest := true
default StopTracingRequest := false
default TtyWinResizeRequest := true
default UpdateContainerRequest := false
default UpdateEphemeralMountsRequest := false
default UpdateInterfaceRequest := false
default UpdateRoutesRequest := false
default VolumeStatsRequest := false
default WaitProcessRequest := true
default WriteStreamRequest := false

# AllowRequestsFailingPolicy := true configures the Agent to *allow any
# requests causing a policy failure*. This is an unsecure configuration
# but is useful for allowing unsecure pods to start, then connect to
# them and inspect OPA logs for the root cause of a failure.
default AllowRequestsFailingPolicy := false

# Constants
S_NAME_KEY = "io.kubernetes.cri.sandbox-name"
S_NAMESPACE_KEY = "io.kubernetes.cri.sandbox-namespace"
CRI_CONTAINER_TYPE_KEY = "io.kubernetes.cri.container-type"
KATA_CONTAINER_TYPE_KEY = "io.katacontainers.pkg.oci.container_type"
CDI_VFIO_ANNOTATION_PREFIX = "cdi.k8s.io/vfio"
VFIO_PCI_ADDRESS_REGEX = "^[0-9a-fA-F]{4}:[0-9a-fA-F]{2}:[01][0-9a-fA-F]\\.[0-7]=[0-9a-fA-F]{2}/[0-9a-fA-F]{2}(\\.[0-7])?$"

CreateContainerRequest := {"ops": ops, "allowed": true} if {
    # Check if the input request should be rejected even before checking the
    # policy_data.containers information.
    allow_create_container_input

    i_oci := input.OCI
    i_storages := input.storages
    i_devices := input.devices

    # array of possible state operations
    ops_builder := []

    # Check if any element from the policy_data.containers array allows the input request.
    some idx, p_container in policy_data.containers
    print("======== CreateContainerRequest: trying next policy container")

    p_pidns := p_container.sandbox_pidns
    i_pidns := input.sandbox_pidns
    print("CreateContainerRequest: p_pidns =", p_pidns, "i_pidns =", i_pidns)
    p_pidns == i_pidns

    p_oci := p_container.OCI

    # check sandbox name and namespace
    identity := allow_sandbox_identity(p_oci, i_oci.Annotations[S_NAME_KEY], i_oci.Annotations[S_NAMESPACE_KEY], ops_builder)

    print("CreateContainerRequest: p Version =", p_oci.Version, "i Version =", i_oci.Version)
    p_oci.Version == i_oci.Version

    print("CreateContainerRequest: p Readonly =", p_oci.Root.Readonly, "i Readonly =", i_oci.Root.Readonly)
    p_oci.Root.Readonly == i_oci.Root.Readonly

    allow_anno(p_container, i_oci)

    allow_by_sandbox_name(p_container, i_oci, i_storages, identity.name, identity.namespace)

    p_devices := p_container.devices
    allow_devices(p_devices, i_devices, i_oci)

    ret := allow_linux(identity.ops, p_oci, i_oci)
    ret.allowed

    # save to policy state
    # key: "p_container_idx", where idx = index of p_container in the policy_data.containers array
    # value: input.container_id (not suitable as a policy state key because it is provided by the untrusted host)
    key := get_state_container_key(idx)
    value := input.container_id
    print("CreateContainerRequest: adding container state: key = ", key, "value =", value)
    add_p_container_to_state := state_allows(key, value)
    ops := concat_op_if_not_null(ret.ops, add_p_container_to_state)

    print("CreateContainerRequest: true, ops =", ops)
}

allow_create_container_input if {
    print("allow_create_container_input: input =", input)

    count(input.shared_mounts) == 0
    is_null(input.string_user)

    i_oci := input.OCI
    is_null(i_oci.Hooks)
    is_null(i_oci.Solaris)
    is_null(i_oci.Windows)

    i_linux := i_oci.Linux
    count(i_linux.GIDMappings) == 0
    count(i_linux.MountLabel) == 0
    count(i_linux.Resources.Devices) == 0
    count(i_linux.RootfsPropagation) == 0
    count(i_linux.UIDMappings) == 0
    is_null(i_linux.IntelRdt)
    is_null(i_linux.Resources.BlockIO)
    is_null(i_linux.Resources.Network)
    is_null(i_linux.Resources.Pids)
    is_null(i_linux.Seccomp)

    allow_cgroups_path(i_linux.CgroupsPath)

    i_process := i_oci.Process
    count(i_process.SelinuxLabel) == 0
    count(i_process.User.Username) == 0

    print("allow_create_container_input: true")
}

# Check the sandbox name and namespace annotations of the input against the
# policy container. Returns the validated name and namespace, and the state
# operations (appended to ops) that pin them for the remaining containers of
# the pod.
allow_sandbox_identity(p_oci, i_name, i_namespace, ops) := result if {
    p_name_re := p_oci.Annotations[S_NAME_KEY]
    print("allow_sandbox_identity: p_name_re =", p_name_re, "i_name =", i_name)
    regex.match(p_name_re, i_name)
    add_name_to_state := state_allows("sandbox_name", i_name)

    p_namespace := p_oci.Annotations[S_NAMESPACE_KEY]
    print("allow_sandbox_identity: p_namespace =", p_namespace, "i_namespace =", i_namespace)
    # If there was no namespace on the original resource p_namespace is empty and we allow any namespace.
    p_namespace in ["", i_namespace]
    add_namespace_to_state := state_allows("namespace", i_namespace)

    result := {
        "name": i_name,
        "namespace": i_namespace,
        "ops": concat_op_if_not_null(concat_op_if_not_null(ops, add_name_to_state), add_namespace_to_state),
    }
}

# key hasn't been seen before, save key, value pair to state
state_allows(key, value) = action if {
  state := get_state()
  print("state_allows 1: state[key] =", state[key], "value =", value)
  not state[key]
  print("state_allows 1: saving to state key =", key, "value =", value)
  path := get_state_path(key)
  action := {
    "op": "add",
    "path": path,
    "value": value,
  }
}

# value matches what's in state, allow it
state_allows(key, value) = action if {
  print("state_allows 2: start")
  state := get_state()
  print("state_allows 2: state[key] =", state[key], "value =", value)
  value == state[key]
  print("state_allows 2: found key =", key, "value =", value, " in state")
  action := null
}

# delete key=value from state
state_del_key(key) = action if {
  print("state_del_key: ", key)
  state := get_state()
  print("state_del_key: deleting from state key =", key)
  path := get_state_path(key)
  action := {
    "op": "remove",
    "path": path,
  }
}

# helper functions to interact with the state
get_state() = state if {
  state := data["pstate"]
}

get_state_val(key) = value if {
    state := get_state()
    value := state[key]
}

get_state_path(key) = path if {
    # prepend "/pstate/" to key
    path := concat("/", ["/pstate", key])
}

# Helper functions to conditionally concatenate op is not null
concat_op_if_not_null(ops, op) = result if {
    op == null
    result := ops
}

concat_op_if_not_null(ops, op) = result if {
    op != null
    result := array.concat(ops, [op])
}

# Reject unexpected annotations.
allow_anno(p_container, i_oci) if {
    print("allow_anno 1: start")

    not i_oci.Annotations

    print("allow_anno 1: true")
}
allow_anno(p_container, i_oci) if {
    p_oci := p_container.OCI

    print("allow_anno 2: p Annotations =", p_oci.Annotations)
    print("allow_anno 2: i Annotations =", i_oci.Annotations)

    every i_key, i_value in i_oci.Annotations {
        allow_anno_key_value(i_key, i_value, p_container)
    }

    print("allow_anno 2: true")
}

allow_anno_key_value(i_key, i_value, p_container) if {
    print("allow_anno_key_value 1: i key =", i_key)

    startswith(i_key, "io.kubernetes.cri.")

    print("allow_anno_key_value 1: true")
}
allow_anno_key_value(i_key, i_value, p_container) if {
    print("allow_anno_key_value 2: i key =", i_key)

    some p_key, _ in p_container.OCI.Annotations
    p_key == i_key

    print("allow_anno_key_value 2: true")
}
allow_anno_key_value(i_key, i_value, p_container) if {
    print("allow_anno_key_value 3: i key =", i_key, "i_value =", i_value)

    some p_key_regex, p_value_regex in p_container.runtime_anno_patterns
    print("allow_anno_key_value 3: p_key_regex =", p_key_regex, "p_value_regex =", p_value_regex)

    regex.match(p_key_regex, i_key)
    regex.match(p_value_regex, i_value)

    print("allow_anno_key_value 3: true")
}

# Correlate the sandbox name and namespace (validated by
# allow_sandbox_identity) with other annotations and process fields.
allow_by_sandbox_name(p_container, i_oci, i_storages, s_name, s_namespace) if {
    print("allow_by_sandbox_name: start")

    p_oci := p_container.OCI

    allow_by_container_types(p_oci, i_oci, s_name, s_namespace)
    allow_by_bundle_or_sandbox_id(p_container, i_oci, i_storages)
    allow_process(p_oci.Process, i_oci.Process, s_name, s_namespace)

    print("allow_by_sandbox_name: true")
}

# Classify an OCI specification using its paired
# "io.kubernetes.cri.container-type" and
# "io.katacontainers.pkg.oci.container_type" annotations. Supported
# pairs are "sandbox"/"pod_sandbox" and "container"/"pod_container".
container_role(oci) := "sandbox" if {
    annotations := oci.Annotations
    annotations[CRI_CONTAINER_TYPE_KEY] == "sandbox"
    annotations[KATA_CONTAINER_TYPE_KEY] == "pod_sandbox"
}

container_role(oci) := "container" if {
    annotations := oci.Annotations
    annotations[CRI_CONTAINER_TYPE_KEY] == "container"
    annotations[KATA_CONTAINER_TYPE_KEY] == "pod_container"
}

# Check that the policy and input OCI specifications designate the same
# supported container role. Then validate annotations specific to that
# role.
allow_by_container_types(p_oci, i_oci, s_name, s_namespace) if {
    print("allow_by_container_types: checking container type annotations")

    p_role := container_role(p_oci)
    i_role := container_role(i_oci)
    print("allow_by_container_types: p_role =", p_role, "i_role =", i_role)
    p_role == i_role

    allow_by_container_type(i_role, p_oci, i_oci, s_name, s_namespace)

    print("allow_by_container_types: true")
}

allow_by_container_type(role, p_oci, i_oci, s_name, s_namespace) if {
    print("allow_by_container_type 1: role =", role)
    role == "sandbox"

    allow_sandbox_container_name(p_oci, i_oci)
    allow_sandbox_net_namespace(p_oci, i_oci)
    allow_sandbox_log_directory(p_oci, i_oci, s_name, s_namespace)

    print("allow_by_container_type 1: true")
}

allow_by_container_type(role, p_oci, i_oci, s_name, s_namespace) if {
    print("allow_by_container_type 2: role =", role)
    role == "container"

    allow_container_name(p_oci, i_oci)
    allow_net_namespace(p_oci, i_oci)
    allow_log_directory(p_oci, i_oci)

    print("allow_by_container_type 2: true")
}

# "io.kubernetes.cri.container-name" annotation
allow_sandbox_container_name(p_oci, i_oci) if {
    print("allow_sandbox_container_name: start")

    container_annotation_missing(p_oci, i_oci, "io.kubernetes.cri.container-name")

    print("allow_sandbox_container_name: true")
}

allow_container_name(p_oci, i_oci) if {
    print("allow_container_name: start")

    allow_container_annotation(p_oci, i_oci, "io.kubernetes.cri.container-name")

    print("allow_container_name: true")
}

container_annotation_missing(p_oci, i_oci, key) if {
    print("container_annotation_missing:", key)

    not p_oci.Annotations[key]
    not i_oci.Annotations[key]

    print("container_annotation_missing: true")
}

allow_container_annotation(p_oci, i_oci, key) if {
    print("allow_container_annotation: key =", key)

    p_value := p_oci.Annotations[key]
    i_value := i_oci.Annotations[key]
    print("allow_container_annotation: p_value =", p_value, "i_value =", i_value)

    p_value == i_value

    print("allow_container_annotation: true")
}

# "nerdctl/network-namespace" annotation
allow_sandbox_net_namespace(p_oci, i_oci) if {
    print("allow_sandbox_net_namespace: start")

    key := "nerdctl/network-namespace"

    p_namespace := p_oci.Annotations[key]
    i_namespace := i_oci.Annotations[key]
    print("allow_sandbox_net_namespace: p_namespace =", p_namespace, "i_namespace =", i_namespace)

    regex.match(p_namespace, i_namespace)

    print("allow_sandbox_net_namespace: true")
}

allow_net_namespace(p_oci, i_oci) if {
    print("allow_net_namespace: start")

    key := "nerdctl/network-namespace"

    not p_oci.Annotations[key]
    not i_oci.Annotations[key]

    print("allow_net_namespace: true")
}

# "io.kubernetes.cri.sandbox-log-directory" annotation
allow_sandbox_log_directory(p_oci, i_oci, s_name, s_namespace) if {
    print("allow_sandbox_log_directory: start")

    key := "io.kubernetes.cri.sandbox-log-directory"

    p_dir := p_oci.Annotations[key]
    regex1 := replace(p_dir, "$(sandbox-name)", s_name)
    regex2 := replace(regex1, "$(sandbox-namespace)", s_namespace)
    print("allow_sandbox_log_directory: regex2 =", regex2)

    i_dir := i_oci.Annotations[key]
    print("allow_sandbox_log_directory: i_dir =", i_dir)

    regex.match(regex2, i_dir)

    print("allow_sandbox_log_directory: true")
}

allow_log_directory(p_oci, i_oci) if {
    print("allow_log_directory: start")

    key := "io.kubernetes.cri.sandbox-log-directory"

    not p_oci.Annotations[key]
    not i_oci.Annotations[key]

    print("allow_log_directory: true")
}

allow_devices(p_devices, i_devices, i_oci) if {
    print("allow_devices: start")

    vfio_device_path := policy_data.devices.vfio.device_path

    p_volume_devices := [d | d := p_devices[_]; d.container_path != vfio_device_path]
    i_volume_devices := [d | d := i_devices[_]; not startswith(d.container_path, vfio_device_path)]
    print("allow_devices: p_volume_devices =", p_volume_devices, "i_volume_devices =", i_volume_devices)
    allow_volume_devices(p_volume_devices, i_volume_devices)

    p_vfio_devices := [d | d := p_devices[_]; d.container_path == vfio_device_path]
    i_vfio_devices := [d | d := i_devices[_]; startswith(d.container_path, vfio_device_path)]
    print("allow_devices: p_vfio_devices =", p_vfio_devices, "i_vfio_devices =", i_vfio_devices)
    allow_vfio_devices(p_vfio_devices, i_vfio_devices, i_oci)

    print("allow_devices: true")
}

allow_volume_devices(p_volume_devices, i_volume_devices) if {
    print("allow_volume_devices: start")

    every i_volume_device in i_volume_devices {
        some p_device in p_volume_devices
        p_device.container_path == i_volume_device.container_path
    }

    print("allow_volume_devices: true")
}

allow_vfio_devices(p_vfio_devices, i_vfio_devices, i_oci) if {
    print("allow_vfio_devices: start")

    every i_vfio_device in i_vfio_devices {
        allow_vfio_device(p_vfio_devices, i_vfio_device)
    }

    allow_vfio_device_cdi_correlation(p_vfio_devices, i_vfio_devices, i_oci)

    print("allow_vfio_devices: true")
}

allow_vfio_device(p_vfio_devices, i_vfio_device) if {
    print("allow_vfio_device: start")

    some p_device in p_vfio_devices

    vfio_device_path := policy_data.devices.vfio.device_path
    startswith(i_vfio_device.container_path, vfio_device_path)
    suffix := trim_prefix(i_vfio_device.container_path, vfio_device_path)
    regex.match("^[0-9]+$", suffix)

    i_vfio_device.id == concat("", ["vfio", suffix])

    i_vfio_device.type_ == p_device.type_

    i_vfio_device.vm_path == p_device.vm_path

    count(i_vfio_device.options) > 0
    every option in i_vfio_device.options {
        regex.match(VFIO_PCI_ADDRESS_REGEX, option)
    }
    print("allow_vfio_device: true")
}

get_cdi_vfio_anno_suffixes(annotations) := [suffix |
    some key, _ in annotations
    startswith(key, CDI_VFIO_ANNOTATION_PREFIX)
    suffix := trim_prefix(key, CDI_VFIO_ANNOTATION_PREFIX)
    regex.match("^[0-9]+$", suffix)
]

allow_vfio_device_cdi_correlation(p_vfio_devices, i_vfio_devices, i_oci) if {
    print("allow_vfio_device_cdi_correlation 1: start")

    count(i_vfio_devices) == 0
    count(p_vfio_devices) == 0

    print("allow_vfio_device_cdi_correlation 1: true")
}

# VFIO device hot-plug: input VFIO devices are present.
# Input VFIO devices must match policy VFIO devices and unique set of CDI annotations.
allow_vfio_device_cdi_correlation(p_vfio_devices, i_vfio_devices, i_oci) if {
    print("allow_vfio_device_cdi_correlation 2: start")

    count(i_vfio_devices) == count(p_vfio_devices)

    vfio_device_path := policy_data.devices.vfio.device_path
    vfio_numbers := [suffix |
        d := i_vfio_devices[_];
        suffix := trim_prefix(d.container_path, vfio_device_path);
        regex.match("^[0-9]+$", suffix)
    ]
    # Convert array to set to reject possible duplicate entries in the array
    count(vfio_numbers) == count({n | n := vfio_numbers[_]})

    cdi_suffixes := get_cdi_vfio_anno_suffixes(i_oci.Annotations)
    count(cdi_suffixes) == count({s | s := cdi_suffixes[_]})
    {n | n := vfio_numbers[_]} == {s | s := cdi_suffixes[_]}

    print("allow_vfio_device_cdi_correlation 2: true")
}

# VFIO device cold-plug: no input VFIO devices expected.
# Number of VFIO policy devices must match unique set of CDI annotations.
allow_vfio_device_cdi_correlation(p_vfio_devices, i_vfio_devices, i_oci) if {
    print("allow_vfio_device_cdi_correlation 3: start")

    count(i_vfio_devices) == 0
    count(p_vfio_devices) > 0

    cdi_suffixes := get_cdi_vfio_anno_suffixes(i_oci.Annotations)
    count(cdi_suffixes) == count({s | s := cdi_suffixes[_]})
    count(cdi_suffixes) == count(p_vfio_devices)

    print("allow_vfio_device_cdi_correlation 3: true")
}

allow_linux(state_ops, p_oci, i_oci) := {"ops": ops, "allowed": true} if {
    p_namespaces := p_oci.Linux.Namespaces
    print("allow_linux: p namespaces =", p_namespaces)

    p_namespaces_normalized := [
        {"Path": obj.Path, "Type": normalize_namespace_type(obj.Type)}
        | obj := p_namespaces[_]
    ]

    i_namespaces := i_oci.Linux.Namespaces
    print("allow_linux: i namespaces =", i_namespaces)

    i_namespace_without_network_normalized := [
        {"Path": obj.Path, "Type": normalize_namespace_type(obj.Type)}
        | obj := i_namespaces[_]; obj.Type != "network"; obj.Type != "cgroup"
    ]

    print("allow_linux: p_namespaces_normalized =", p_namespaces_normalized)
    print("allow_linux: i_namespace_without_network_normalized =", i_namespace_without_network_normalized)

    p_namespaces_normalized == i_namespace_without_network_normalized

    allow_masked_paths(p_oci, i_oci)
    allow_readonly_paths(p_oci, i_oci)
    allow_linux_devices(p_oci.Linux.Devices, i_oci.Linux.Devices)
    allow_linux_sysctl(p_oci.Linux, i_oci.Linux)
    ret := allow_network_namespace_start(state_ops, p_oci, i_oci)
    ret.allowed

    ops := ret.ops

    print("allow_linux: true")
}

# Retrieve the "network" namespace from the input data and pass it on for the
# network namespace policy checks.
allow_network_namespace_start(state_ops, p_oci, i_oci) := {"ops": ops, "allowed": true} if {
    print("allow_network_namespace start: start")

    p_namespaces := p_oci.Linux.Namespaces
    print("allow_network_namespace start: p namespaces =", p_namespaces)

    i_namespaces := i_oci.Linux.Namespaces
    print("allow_network_namespace start: i namespaces =", i_namespaces)

    # Return path of the "network" namespace
    network_ns := [obj | obj := i_namespaces[_]; obj.Type == "network"]

    print("allow_network_namespace start: network_ns =", network_ns)

    ret := allow_network_namespace(state_ops, network_ns)
    ret.allowed

    ops := ret.ops
}

# This rule is when there's no network namespace in the input data.
allow_network_namespace(state_ops, network_ns) := {"ops": ops, "allowed": true} if {
    count(network_ns) == 0

    network_ns_path = ""

    add_network_namespace_to_state := state_allows("network_namespace", network_ns_path)
    ops := concat_op_if_not_null(state_ops, add_network_namespace_to_state)

    print("allow_network_namespace 1: true")
}

# This rule is when there's exactly one network namespace in the input data.
allow_network_namespace(state_ops, network_ns) := {"ops": ops, "allowed": true} if {
    count(network_ns) == 1

    add_network_namespace_to_state := state_allows("network_namespace", network_ns[0].Path)
    ops := concat_op_if_not_null(state_ops, add_network_namespace_to_state)

    print("allow_network_namespace 2: true")
}

allow_masked_paths(p_oci, i_oci) if {
    p_paths := p_oci.Linux.MaskedPaths
    print("allow_masked_paths 1: p_paths =", p_paths)

    i_paths := i_oci.Linux.MaskedPaths
    print("allow_masked_paths 1: i_paths =", i_paths)

    allow_masked_paths_array(p_paths, i_paths)

    print("allow_masked_paths 1: true")
}
allow_masked_paths(p_oci, i_oci) if {
    print("allow_masked_paths 2: start")

    not p_oci.Linux.MaskedPaths
    not i_oci.Linux.MaskedPaths

    print("allow_masked_paths 2: true")
}

# All the policy masked paths must be masked in the input data too.
# Input is allowed to have more masked paths than the policy.
allow_masked_paths_array(p_array, i_array) if {
    every p_elem in p_array {
        allow_masked_path(p_elem, i_array)
    }
}

allow_masked_path(p_elem, i_array) if {
    print("allow_masked_path: p_elem =", p_elem)

    some i_elem in i_array
    p_elem == i_elem

    print("allow_masked_path: true")
}

allow_readonly_paths(p_oci, i_oci) if {
    p_paths := p_oci.Linux.ReadonlyPaths
    print("allow_readonly_paths 1: p_paths =", p_paths)

    i_paths := i_oci.Linux.ReadonlyPaths
    print("allow_readonly_paths 1: i_paths =", i_paths)

    allow_readonly_paths_array(p_paths, i_paths, i_oci.Linux.MaskedPaths)

    print("allow_readonly_paths 1: true")
}
allow_readonly_paths(p_oci, i_oci) if {
    print("allow_readonly_paths 2: start")

    not p_oci.Linux.ReadonlyPaths
    not i_oci.Linux.ReadonlyPaths

    print("allow_readonly_paths 2: true")
}

# All the policy readonly paths must be either:
# - Present in the input readonly paths, or
# - Present in the input masked paths.
# Input is allowed to have more readonly paths than the policy.
allow_readonly_paths_array(p_array, i_array, masked_paths) if {
    every p_elem in p_array {
        allow_readonly_path(p_elem, i_array, masked_paths)
    }
}

allow_readonly_path(p_elem, i_array, masked_paths) if {
    print("allow_readonly_path 1: p_elem =", p_elem)

    some i_elem in i_array
    p_elem == i_elem

    print("allow_readonly_path 1: true")
}
allow_readonly_path(p_elem, i_array, masked_paths) if {
    print("allow_readonly_path 2: p_elem =", p_elem)

    some i_masked in masked_paths
    p_elem == i_masked

    print("allow_readonly_path 2: true")
}

allow_linux_devices(p_devices, i_devices) if {
    print("allow_linux_devices: start")
    every i_device in i_devices {
        print("allow_linux_devices: i_device =", i_device)
        some p_device in p_devices
        i_device.Path == p_device.Path
    }
    print("allow_linux_devices: true")
}

allow_linux_sysctl(p_linux, i_linux) if {
    print("allow_linux_sysctl 1: start")
    not i_linux.Sysctl
    print("allow_linux_sysctl 1: true")
}

allow_linux_sysctl(p_linux, i_linux) if {
    print("allow_linux_sysctl 2: start")
    p_sysctl := p_linux.Sysctl
    i_sysctl := i_linux.Sysctl
    every i_name, i_val in i_sysctl {
        print("allow_linux_sysctl 2: i_name =", i_name, "i_val =", i_val)
        p_sysctl[i_name] == i_val
    }
    print("allow_linux_sysctl 2: true")
}

# Check the consistency of the bundle-id and sandbox-id with other request fields.
allow_by_bundle_or_sandbox_id(p_container, i_oci, i_storages) if {
    print("allow_by_bundle_or_sandbox_id: start")

    p_oci := p_container.OCI
    key := "io.kubernetes.cri.sandbox-id"

    p_regex := p_oci.Annotations[key]
    sandbox_id := i_oci.Annotations[key]

    print("allow_by_bundle_or_sandbox_id: sandbox_id =", sandbox_id, "regex =", p_regex)
    regex.match(p_regex, sandbox_id)

    bundle_id := input.container_id
    bundle_re := "^[a-f0-9]{64}$"
    print("allow_by_bundle_or_sandbox_id: bundle_id =", bundle_id, "regex =", bundle_re)
    regex.match(bundle_re, bundle_id)

    i_root := i_oci.Root.Path
    p_root_pattern1 := p_oci.Root.Path
    p_root_pattern2 := replace(p_root_pattern1, "$(root_path)", policy_data.common.root_path)
    p_root := replace(p_root_pattern2, "$(bundle-id)", bundle_id)
    print("allow_by_bundle_or_sandbox_id: i_root =", i_root, "p_root =", p_root)
    i_root == p_root

    # Match each input mount with a Policy mount.
    # Reject possible attempts to match multiple input mounts with a single Policy mount.
    p_matches := { p_index | some i_index; p_index = allow_mount(p_oci, i_oci.Mounts[i_index], i_storages, bundle_id, sandbox_id) }

    print("allow_by_bundle_or_sandbox_id: p_matches =", p_matches)
    count(p_matches) == count(i_oci.Mounts)

    allow_storages(p_container, i_storages, bundle_id, sandbox_id)

    print("allow_by_bundle_or_sandbox_id: true")
}

allow_process_common(p_process, i_process, s_name, s_namespace) if {
    print("allow_process_common: p_process =", p_process)
    print("allow_process_common: i_process = ", i_process)
    print("allow_process_common: s_name =", s_name)

    p_process.Cwd == i_process.Cwd
    p_process.NoNewPrivileges == i_process.NoNewPrivileges

    allow_user(p_process, i_process)
    allow_env(p_process, i_process, s_name, s_namespace)

    print("allow_process_common: true")
}

# Compare the OCI Process field of a policy container with the input OCI Process from a CreateContainerRequest
allow_process(p_process, i_process, s_name, s_namespace) if {
    print("allow_process: start")

    allow_args(p_process, i_process, s_name)
    allow_process_common(p_process, i_process, s_name, s_namespace)
    allow_caps(p_process.Capabilities, i_process.Capabilities)
    p_process.Terminal == i_process.Terminal

    print("allow_process: true")
}

# Compare the OCI Process field of a policy container with the input process field from ExecProcessRequest
allow_interactive_process(p_process, i_process, s_name, s_namespace) if {
    print("allow_interactive_process: start")

    allow_process_common(p_process, i_process, s_name, s_namespace)
    allow_exec_caps(i_process.Capabilities)

    # These are commands enabled using ExecProcessRequest commands and/or regex from the settings file.
    # They can be executed interactively so allow them to use any value for i_process.Terminal.

    print("allow_interactive_process: true")
}

# Compare the OCI Process field of a policy container with the input process field from ExecProcessRequest
allow_probe_process(p_process, i_process, s_name, s_namespace) if {
    print("allow_probe_process: start")

    allow_process_common(p_process, i_process, s_name, s_namespace)
    allow_exec_caps(i_process.Capabilities)
    p_process.Terminal == i_process.Terminal

    print("allow_probe_process: true")
}

allow_user(p_process, i_process) if {
    p_user := p_process.User
    i_user := i_process.User

    print("allow_user: input uid =", i_user.UID, "policy uid =", p_user.UID)
    p_user.UID == i_user.UID

    print("allow_user: input gid =", i_user.GID, "policy gid =", p_user.GID)
    p_user.GID == i_user.GID

    print("allow_user: input additionalGids =", i_user.AdditionalGids, "policy additionalGids =", p_user.AdditionalGids)
    {e | some e in p_user.AdditionalGids} == {e | some e in i_user.AdditionalGids}
}

allow_args(p_process, i_process, s_name) if {
    print("allow_args 1: no args")

    not p_process.Args
    not i_process.Args

    print("allow_args 1: true")
}
allow_args(p_process, i_process, s_name) if {
    print("allow_args 2: policy args =", p_process.Args)
    print("allow_args 2: input args =", i_process.Args)

    count(p_process.Args) == count(i_process.Args)

    every i, i_arg in i_process.Args {
        allow_arg(i, i_arg, p_process, s_name)
    }

    print("allow_args 2: true")
}
allow_arg(i, i_arg, p_process, s_name) if {
    p_arg := p_process.Args[i]
    print("allow_arg 1: i =", i, "i_arg =", i_arg, "p_arg =", p_arg)

    p_arg2 := replace(p_arg, "$$", "$")
    p_arg2 == i_arg

    print("allow_arg 1: true")
}
allow_arg(i, i_arg, p_process, s_name) if {
    p_arg := p_process.Args[i]
    print("allow_arg 2: i =", i, "i_arg =", i_arg, "p_arg =", p_arg)

    # Accepts any value. genpolicy only emits this placeholder when allow_unsafe_variables enables it.
    contains(p_arg, "$(node-name)")

    print("allow_arg 2: true")
}
allow_arg(i, i_arg, p_process, s_name) if {
    p_arg := p_process.Args[i]
    print("allow_arg 3: i =", i, "i_arg =", i_arg, "p_arg =", p_arg)

    p_arg2 := replace(p_arg, "$$", "$")
    p_arg3 := replace(p_arg2, "$(sandbox-name)", s_name)
    print("allow_arg 3: p_arg3 =", p_arg3)
    p_arg3 == i_arg

    print("allow_arg 3: true")
}

# OCI process.Env field
allow_env(p_process, i_process, s_name, s_namespace) if {
    print("allow_env: p env =", p_process.Env)
    print("allow_env: i env =", i_process.Env)

    every i_var in i_process.Env {
        print("allow_env: i_var =", i_var)
        allow_var(p_process, i_process, i_var, s_name, s_namespace)
    }

    print("allow_env: true")
}

# Allow input env variables that are present in the policy data too.
allow_var(p_process, i_process, i_var, s_name, s_namespace) if {
    some p_var in p_process.Env
    p_var == i_var
    print("allow_var 1: true")
}

# Match input with one of the policy variables, after substituting $(sandbox-name).
allow_var(p_process, i_process, i_var, s_name, s_namespace) if {
    some p_var in p_process.Env
    p_var2 := replace(p_var, "$(sandbox-name)", s_name)

    print("allow_var 2: p_var2 =", p_var2)
    p_var2 == i_var
    print("allow_var 2: true")
}

# Allow input env variables that match with a request_defaults regex.
allow_var(p_process, i_process, i_var, s_name, s_namespace) if {
    some p_regex1 in policy_data.request_defaults.CreateContainerRequest.allow_env_regex
    p_regex2 := replace(p_regex1, "$(ipv4_a)", policy_data.common.ipv4_a)
    p_regex3 := replace(p_regex2, "$(ip_p)", policy_data.common.ip_p)
    p_regex4 := replace(p_regex3, "$(svc_name_downward_env)", policy_data.common.svc_name_downward_env)
    p_regex5 := replace(p_regex4, "$(dns_label)", policy_data.common.dns_label)

    print("allow_var 3: p_regex5 =", p_regex5)
    regex.match(p_regex5, i_var)

    print("allow_var 3: true")
}

# Allow fieldRef "fieldPath: status.podIP" values.
allow_var(p_process, i_process, i_var, s_name, s_namespace) if {
    name_value := split(i_var, "=")
    count(name_value) == 2
    is_ip(name_value[1])

    some p_var in p_process.Env
    allow_pod_ip_var(name_value[0], p_var)

    print("allow_var 4: true")
}

# Allow common fieldRef variables.
allow_var(p_process, i_process, i_var, s_name, s_namespace) if {
    name_value := split(i_var, "=")
    count(name_value) == 2

    some p_var in p_process.Env
    p_name_value := split(p_var, "=")
    count(p_name_value) == 2

    p_name_value[0] == name_value[0]

    # Accepts any value. genpolicy only emits these placeholders when allow_unsafe_variables enables them.
    always_allowed := ["$(node-name)", "$(pod-uid)"]
    some allowed in always_allowed
    contains(p_name_value[1], allowed)

    print("allow_var 5: true")
}

# Allow fieldRef "fieldPath: status.hostIP" values.
allow_var(p_process, i_process, i_var, s_name, s_namespace) if {
    name_value := split(i_var, "=")
    count(name_value) == 2
    is_ip(name_value[1])

    some p_var in p_process.Env
    allow_host_ip_var(name_value[0], p_var)

    print("allow_var 6: true")
}

# Allow resourceFieldRef values (e.g., "limits.cpu").
allow_var(p_process, i_process, i_var, s_name, s_namespace) if {
    name_value := split(i_var, "=")
    count(name_value) == 2

    some p_var in p_process.Env
    p_name_value := split(p_var, "=")
    count(p_name_value) == 2

    p_name_value[0] == name_value[0]

    # Accepts any value. genpolicy only emits these placeholders when allow_unsafe_variables enables them.
    always_allowed = ["$(resource-field)", "$(missing-annotation)"]
    some allowed in always_allowed
    contains(p_name_value[1], allowed)

    print("allow_var 7: true")
}

allow_var(p_process, i_process, i_var, s_name, s_namespace) if {
    some p_var in p_process.Env
    p_var2 := replace(p_var, "$(sandbox-namespace)", s_namespace)

    print("allow_var 8: p_var2 =", p_var2)
    p_var2 == i_var

    print("allow_var 8: true")
}

allow_pod_ip_var(var_name, p_var) if {
    print("allow_pod_ip_var: var_name =", var_name, "p_var =", p_var)

    p_name_value := split(p_var, "=")
    count(p_name_value) == 2

    p_name_value[0] == var_name
    p_name_value[1] == "$(pod-ip)"

    print("allow_pod_ip_var: true")
}

allow_host_ip_var(var_name, p_var) if {
    print("allow_host_ip_var: var_name =", var_name, "p_var =", p_var)

    p_name_value := split(p_var, "=")
    count(p_name_value) == 2

    p_name_value[0] == var_name
    p_name_value[1] == "$(host-ip)"

    print("allow_host_ip_var: true")
}

is_ip(value) if {
    bytes = split(value, ".")
    count(bytes) == 4

    is_ip_first_byte(bytes[0])
    is_ip_other_byte(bytes[1])
    is_ip_other_byte(bytes[2])
    is_ip_other_byte(bytes[3])
}
is_ip_first_byte(component) if {
    number = to_number(component)
    number >= 1
    number <= 255
}
is_ip_other_byte(component) if {
    number = to_number(component)
    number >= 0
    number <= 255
}

allow_mount(p_oci, i_mount, i_storages, bundle_id, sandbox_id):= p_index if {
    print("-------- allow_mount 1: i_mount =", i_mount)

    some p_index, p_mount in p_oci.Mounts

    print("allow_mount 1: p_mount =", p_mount)
    # check_mount expects a regex in the source field, other p_mounts are not eligible for this rule.
    p_mount.source != ""
    p_mount.source != "$(guest-volume)"
    check_mount(p_mount, i_mount, bundle_id, sandbox_id)

    print("allow_mount 1: true, p_index =", p_index)
}
allow_mount(p_oci, i_mount, i_storages, bundle_id, sandbox_id):= p_index if {
    print("-------- allow_mount 2: i_mount =", i_mount)

    some p_index, p_mount in p_oci.Mounts
    print("allow_mount 2: p_mount =", p_mount)

    p_mount.destination == i_mount.destination
    p_mount.type_ == i_mount.type_
    p_mount.options == i_mount.options
    # This rule is exclusively for block-based emptyDir mounts, which don't have a source.
    p_mount.source == ""

    some i_storage in i_storages
    print("allow_mount 2: i_storage =", i_storage)

    # Only block storage is a legitimate mount source for this rule.
    i_storage.driver in {"blk", "scsi"}
    i_storage.mount_point == i_mount.source

    print("allow_mount 2: true, p_index =", p_index)
}
allow_mount(p_oci, i_mount, i_storages, bundle_id, sandbox_id):= p_index if {
    print("-------- allow_mount 3: i_mount =", i_mount)

    some p_index, p_mount in p_oci.Mounts
    print("allow_mount 3: p_mount =", p_mount)

    # A watchable volume, mounted by the Guest from a verified EROFS image.
    p_mount.source == "$(guest-volume)"
    p_mount.destination == i_mount.destination
    p_mount.type_ == i_mount.type_
    p_mount.options == i_mount.options

    # The source of the mount identifies the storage, which the Agent mounts
    # at a path of its choosing.
    some i_storage in i_storages
    is_guest_volume_storage(i_storage)
    i_storage.source == i_mount.source

    print("allow_mount 3: true, p_index =", p_index)
}

check_mount(p_mount, i_mount, bundle_id, sandbox_id) if {
    p_mount == i_mount
    print("check_mount 1: true")
}
check_mount(p_mount, i_mount, bundle_id, sandbox_id) if {
    p_mount.destination == i_mount.destination
    p_mount.type_ == i_mount.type_
    p_mount.options == i_mount.options

    mount_source_allows(p_mount, i_mount, bundle_id, sandbox_id)

    print("check_mount 2: true")
}
check_mount(p_mount, i_mount, bundle_id, sandbox_id) if {
    # This check passes if the policy container has RW, the input container has
    # RO and the volume type is sysfs, working around different handling of
    # privileged containers after containerd 2.0.4.
    i_mount.type_ == "sysfs"
    p_mount.type_ == i_mount.type_
    p_mount.destination == i_mount.destination
    p_mount.source == i_mount.source

    i_options := {x | x = i_mount.options[_]} | {"rw"}
    p_options := {x | x = p_mount.options[_]} | {"ro"}
    p_options == i_options

    print("check_mount 3: true")
}

check_mount(p_mount, i_mount, bundle_id, sandbox_id) if {
    # Unified cgroup v2 mounts on newer kernels may add flags genpolicy does not
    # embed (e.g. nsdelegate, memory_recursiveprot). Allow extras listed in
    # policy_data.cluster_config.cgroup_mount_extras_allowed (from genpolicy-settings.json).
    i_mount.type_ == "cgroup"
    p_mount.type_ == "cgroup"
    p_mount.destination == i_mount.destination
    p_mount.source == i_mount.source

    allowed_extras := {x | x = policy_data.cluster_config.cgroup_mount_extras_allowed[_]}

    p_opts := {x | x = p_mount.options[_]}
    i_opts := {x | x = i_mount.options[_]}
    every opt in p_mount.options {
        opt in i_opts
    }

    extras := i_opts - p_opts
    every extra in extras {
        extra in allowed_extras
    }

    mount_source_allows(p_mount, i_mount, bundle_id, sandbox_id)

    print("check_mount 4: true")
}

mount_source_allows(p_mount, i_mount, bundle_id, sandbox_id) if {
    regex1 := p_mount.source
    print("mount_source_allows 1: regex1 =", regex1)

    regex2 := replace(regex1, "$(sfprefix)", policy_data.common.sfprefix)
    print("mount_source_allows 1: regex2 =", regex2)

    regex3 := replace(regex2, "$(cpath)", policy_data.common.cpath)
    print("mount_source_allows 1: regex3 =", regex3)

    regex4 := replace(regex3, "$(bundle-id)", bundle_id)
    print("mount_source_allows 1: regex4 =", regex4)
    regex_match_anchored(regex4, i_mount.source)

    print("mount_source_allows 1: true")
}
mount_source_allows(p_mount, i_mount, bundle_id, sandbox_id) if {
    regex1 := p_mount.source
    print("mount_source_allows 2: regex1 =", regex1)

    regex2 := replace(regex1, "$(sfprefix)", policy_data.common.sfprefix)
    print("mount_source_allows 2: regex2 =", regex2)

    regex3 := replace(regex2, "$(cpath)", policy_data.common.cpath)
    print("mount_source_allows 2: regex3 =", regex3)

    regex4 := replace(regex3, "$(sandbox-id)", sandbox_id)
    print("mount_source_allows 2: regex4 =", regex4)
    regex_match_anchored(regex4, i_mount.source)

    print("mount_source_allows 2: true")
}

# regex.match succeeds on a match anywhere in the input, so a policy mount
# source that is missing "^" and "$" would also accept host-controlled paths
# that merely contain it. Anchor here so that guarantee does not depend on every
# pattern in genpolicy-settings.json carrying its own anchors.
regex_match_anchored(pattern, value) if {
    regex.match(concat("", ["^(?:", pattern, ")$"]), value)
}

######################################################################
# Create container Storages

supported_image_digest(digest) if {
    regex.match("^sha256:[0-9a-f]{64}$", digest)
}

supported_image_digest(digest) if {
    regex.match("^sha384:[0-9a-f]{96}$", digest)
}

supported_image_digest(digest) if {
    regex.match("^sha512:[0-9a-f]{128}$", digest)
}

image_digest(image) := digest if {
    parts := split(image, "@")
    count(parts) == 2
    parts[0] != ""
    digest := parts[1]
    supported_image_digest(digest)
}

expected_image_guest_pull_source(p_container) := "pause" if {
    container_role(p_container.OCI) == "sandbox"
} else := p_container.image if {
    container_role(p_container.OCI) == "container"
}

# Unpinned image references must match byte-for-byte.
allow_image_reference(p_image_source, i_image) if {
    not contains(p_image_source, "@")
    p_image_source == i_image
}

# Pinned image references may use different registries, repositories, or tags,
# but both references must carry the same manifest digest.
allow_image_reference(p_image_source, i_image) if {
    p_digest := image_digest(p_image_source)
    i_digest := image_digest(i_image)
    p_digest == i_digest
}

expected_image_guest_pull_count := 1 if {
    policy_data.cluster_config.guest_pull
} else := 0

allow_storages(p_container, i_storages, bundle_id, sandbox_id) if {
    p_storages := p_container.storages
    print("allow_storages: p_storages =", p_storages)
    print("allow_storages: i_storages =", i_storages)

    p_count := count(p_storages)
    i_count := count(i_storages)
    img_pull_count := count([s | s := i_storages[_]; s.driver == "image_guest_pull"])
    guest_volume_count := count([s | s := i_storages[_]; is_guest_volume_storage(s)])
    print("allow_storages: p_count =", p_count, "i_count =", i_count, "img_pull_count =", img_pull_count,
        "guest_volume_count =", guest_volume_count)

    img_pull_count == expected_image_guest_pull_count
    p_count == i_count - img_pull_count - guest_volume_count

    every i_storage in i_storages {
        allow_storage(p_container, i_storage, bundle_id, sandbox_id)
    }

    print("allow_storages: true")
}

allow_storage(p_container, i_storage, bundle_id, sandbox_id) if {
    some p_storage in p_container.storages

    print("allow_storage: p_storage =", p_storage)
    print("allow_storage: i_storage =", i_storage)

    p_storage.driver == i_storage.driver
    allow_storage_source(p_storage, i_storage, bundle_id)

    allow_storage_base(p_storage, i_storage, bundle_id, sandbox_id)

    print("allow_storage: true")
}
allow_storage(p_container, i_storage, bundle_id, sandbox_id) if {
    print("allow_storage with image_guest_pull: start")
    i_storage.driver == "image_guest_pull"
    i_storage.fstype == "overlay"
    i_storage.fs_group == null
    i_storage.shared == false
    count(i_storage.driver_options) == 0
    count(i_storage.options) == 0

    # image_guest_pull storages always target the rootfs path directly.
    expect_root_path := replace(policy_data.common.root_path, "$(bundle-id)", bundle_id)
    print("allow_storage with image_guest_pull: expect_root_path =", expect_root_path)
    expect_root_path == i_storage.mount_point

    p_image_source := expected_image_guest_pull_source(p_container)
    allow_image_reference(p_image_source, i_storage.source)

    print("allow_storage with image_guest_pull: true")
}
allow_storage(p_container, i_storage, bundle_id, sandbox_id) if {
    print("allow_storage with guest volume: start")

    is_guest_volume_storage(i_storage)
    allow_guest_volume_storage(i_storage)

    # Used by a container mount, which allow_mount checks.
    some i_mount in input.OCI.Mounts
    i_mount.source == i_storage.source

    print("allow_storage with guest volume: true")
}
allow_storage(p_container, i_storage, bundle_id, sandbox_id) if {
    print("allow_storage with scsi: start")

    i_storage.driver == "scsi"
    regex.match("^[0-9]+:[0-9]+$", i_storage.source)

    allow_block_storage(p_container.storages, i_storage, bundle_id, sandbox_id)

    print("allow_storage with scsi: true")
}
allow_storage(p_container, i_storage, bundle_id, sandbox_id) if {
    print("allow_storage with blk: start")

    i_storage.driver == "blk"
    regex.match("^[0-9a-f]{2}(/[0-9a-f]{2})?$", i_storage.source)

    allow_block_storage(p_container.storages, i_storage, bundle_id, sandbox_id)

    print("allow_storage with blk: true")
}

# Watchable volumes that the Agent mounts at a path of its choosing.
is_guest_volume_storage(i_storage) if {
    policy_data.guest_volumes.enabled
    i_storage.mount_point == ""
}

allow_guest_volume_storage(i_storage) if {
    p_volumes := policy_data.guest_volumes
    print("allow_guest_volume_storage: p_volumes =", p_volumes)

    i_storage.fstype == p_volumes.fstype
    allow_block_device_address(i_storage)
    count(i_storage.driver_options) == 0
    i_storage.fs_group == null
    i_storage.shared == false

    # The dm-verity root hash and hash offset depend on the volume contents.
    count(i_storage.options) == count(p_volumes.options)
    every i, p_option in p_volumes.options {
        regex.match(p_option, i_storage.options[i])
    }

    print("allow_guest_volume_storage: true")
}

allow_block_device_address(i_storage) if {
    i_storage.driver == "scsi"
    regex.match("^[0-9]+:[0-9]+$", i_storage.source)
}
allow_block_device_address(i_storage) if {
    i_storage.driver == "blk"
    regex.match("^[01][0-9a-f](/[01][0-9a-f])*$", i_storage.source)
}
allow_block_device_address(i_storage) if {
    i_storage.driver == "mmioblk"
    regex.match("^/dev/vd[a-z]+$", i_storage.source)
}
allow_block_device_address(i_storage) if {
    i_storage.driver == "blk-ccw"
    regex.match("^[0-9a-f]{1,2}\\.[0-3]\\.[0-9a-f]{4}$", i_storage.source)
}

# Validates all storage fields except driver and source.
allow_storage_base(p_storage, i_storage, bundle_id, sandbox_id) if {
    # Not logging as this is reused multiple times.

    p_storage.driver_options == i_storage.driver_options
    p_storage.fs_group       == i_storage.fs_group
    p_storage.fstype         == i_storage.fstype
    p_storage.shared         == i_storage.shared

    allow_mount_point(p_storage, i_storage, bundle_id, sandbox_id)
    allow_storage_options(p_storage, i_storage)
}

allow_block_storage(p_storages, i_storage, bundle_id, sandbox_id) if {
    print("allow_block_storage: start")

    some p_storage in p_storages

    allow_storage_base(p_storage, i_storage, bundle_id, sandbox_id)

    print("allow_block_storage: true")
}

allow_storage_source(p_storage, i_storage, bundle_id) if {
    print("allow_storage_source 1: start")

    p_storage.source == i_storage.source

    print("allow_storage_source 1: true")
}
allow_storage_source(p_storage, i_storage, bundle_id) if {
    print("allow_storage_source 2: start")

    source1 := p_storage.source
    source2 := replace(source1, "$(sfprefix)", policy_data.common.sfprefix)
    source3 := replace(source2, "$(cpath)", policy_data.common.cpath)
    source4 := replace(source3, "$(bundle-id)", bundle_id)

    print("allow_storage_source 2: source =", source4)
    regex.match(source4, i_storage.source)

    print("allow_storage_source 2: true")
}
allow_storage_source(p_storage, i_storage, bundle_id) if {
    print("allow_storage_source 3: start")

    p_storage.driver == "overlayfs"
    i_storage.source == "none"

    print("allow_storage_source 3: true")
}

allow_storage_options(p_storage, i_storage) if {
    print("allow_storage_options 1: start")

    p_storage.driver != "blk"
    p_storage.driver != "overlayfs"
    p_storage.options == i_storage.options

    print("allow_storage_options 1: true")
}

allow_mount_point(p_storage, i_storage, bundle_id, sandbox_id) if {
    print("allow_mount_point 1: start")

    p_storage.fstype == "local"

    mount1 := p_storage.mount_point
    print("allow_mount_point 3: mount1 =", mount1)

    mount2 := replace(mount1, "$(cpath)", policy_data.common.cpath)
    print("allow_mount_point 1: mount2 =", mount2)

    mount3 := replace(mount2, "$(sandbox-id)", sandbox_id)
    print("allow_mount_point 1: mount3 =", mount3)

    regex.match(mount3, i_storage.mount_point)

    print("allow_mount_point 1: true")
}
allow_mount_point(p_storage, i_storage, bundle_id, sandbox_id) if {
    print("allow_mount_point 2: start")

    p_storage.fstype == "bind"

    mount1 := p_storage.mount_point
    print("allow_mount_point 2: mount1 =", mount1)

    mount2 := replace(mount1, "$(cpath)", policy_data.common.cpath)
    print("allow_mount_point 2: mount2 =", mount2)

    mount3 := replace(mount2, "$(bundle-id)", bundle_id)
    print("allow_mount_point 2: mount3 =", mount3)

    regex.match(mount3, i_storage.mount_point)

    print("allow_mount_point 2: true")
}
allow_mount_point(p_storage, i_storage, bundle_id, sandbox_id) if {
    print("allow_mount_point 3: start")

    p_storage.fstype == "tmpfs"

    mount1 := p_storage.mount_point
    print("allow_mount_point 3: mount1 =", mount1)

    regex.match(mount1, i_storage.mount_point)

    print("allow_mount_point 3: true")
}
allow_mount_point(p_storage, i_storage, bundle_id, sandbox_id) if {
    print("allow_mount_point 4: start")

    i_storage.driver == "blk"
    allow_mount_point_by_device_id(p_storage, i_storage)

    print("allow_mount_point 4: true")
}
allow_mount_point(p_storage, i_storage, bundle_id, sandbox_id) if {
    print("allow_mount_point 5: start")

    i_storage.driver == "scsi"
    allow_mount_point_by_device_id(p_storage, i_storage)

    print("allow_mount_point 5: true")
}

allow_mount_point_by_device_id(p_storage, i_storage) if {
    print("allow_mount_point_by_device_id: start")

    mount1 := p_storage.mount_point
    print("allow_mount_point_by_device_id: mount1 =", mount1)

    mount2 := replace(mount1, "$(spath)", policy_data.common.spath)
    print("allow_mount_point_by_device_id: mount2 =", mount2)

    mount3 := replace(mount2, "$(b64_device_id)", base64url.encode(i_storage.source))
    print("allow_mount_point_by_device_id: mount3 =", mount3)

    mount3 == i_storage.mount_point

    print("allow_mount_point_by_device_id: true")
}

# ExecProcessRequest.process.Capabilities
allow_exec_caps(i_caps) if {
    not i_caps.Ambient
    not i_caps.Bounding
    not i_caps.Effective
    not i_caps.Inheritable
    not i_caps.Permitted
}

# OCI.Process.Capabilities
allow_caps(p_caps, i_caps) if {
    print("allow_caps: policy Ambient =", p_caps.Ambient)
    print("allow_caps: input Ambient =", i_caps.Ambient)
    match_caps(p_caps.Ambient, i_caps.Ambient)

    print("allow_caps: policy Bounding =", p_caps.Bounding)
    print("allow_caps: input Bounding =", i_caps.Bounding)
    match_caps(p_caps.Bounding, i_caps.Bounding)

    print("allow_caps: policy Effective =", p_caps.Effective)
    print("allow_caps: input Effective =", i_caps.Effective)
    match_caps(p_caps.Effective, i_caps.Effective)

    print("allow_caps: policy Inheritable =", p_caps.Inheritable)
    print("allow_caps: input Inheritable =", i_caps.Inheritable)
    match_caps(p_caps.Inheritable, i_caps.Inheritable)

    print("allow_caps: policy Permitted =", p_caps.Permitted)
    print("allow_caps: input Permitted =", i_caps.Permitted)
    match_caps(p_caps.Permitted, i_caps.Permitted)
}

match_caps(p_caps, i_caps) if {
    print("match_caps 1: start")

    norm_p_caps := { strip_cap_prefix(c) | c := p_caps[_] }
    norm_i_caps := { strip_cap_prefix(c) | c := i_caps[_] }
    norm_p_caps == norm_i_caps

    print("match_caps 1: true")
}
match_caps(p_caps, i_caps) if {
    print("match_caps 2: start")

    count(p_caps) == 1
    p_caps[0] == "$(default_caps)"

    print("match_caps 2: i_caps =", i_caps)
    print("match_caps 2: default_caps =", policy_data.common.default_caps)

    norm_defaults := { strip_cap_prefix(c) | c := policy_data.common.default_caps[_] }
    norm_input := { strip_cap_prefix(c) | c := i_caps[_] }
    print("match_caps 2: norm_defaults =", norm_defaults)
    print("match_caps 2: norm_input    =", norm_input)

    norm_defaults == norm_input

    print("match_caps 2: true")
}
match_caps(p_caps, i_caps) if {
    print("match_caps 3: start")

    count(p_caps) == 1
    p_caps[0] == "$(privileged_caps)"

    print("match_caps 3: i_caps =", i_caps)
    print("match_caps 3: privileged_caps =", policy_data.common.privileged_caps)

    norm_defaults := { strip_cap_prefix(c) | c := policy_data.common.privileged_caps[_] }
    norm_input    := { strip_cap_prefix(c) | c := i_caps[_] }
    print("match_caps 3: norm_defaults =", norm_defaults)
    print("match_caps 3: norm_input    =", norm_input)

    norm_defaults == norm_input

    print("match_caps 3: true")
}

######################################################################

normalize_namespace_type(type) := normalized_type if {
    lower(type) == "mount"
    normalized_type := "mnt"
} else := normalized_type if {
    normalized_type := type
}

strip_cap_prefix(s) := result if {
    startswith(s, "CAP_")
    result := substring(s, 4, count(s) - 4)
} else := result if {
    result := s
}

check_directory_traversal(i_path) if {
    not regex.match("(^|/)\\.\\.($|/)", i_path)
}

# The Agent derives the cgroup directory from the host-provided OCI
# Linux.CgroupsPath. Its exact value is only known at run time, so the policy
# cannot compare it against policy data - it can only constrain its shape so
# that the Agent cannot be driven outside of the cgroup hierarchy.

# Empty path - the Agent falls back to a path derived from the container id.
allow_cgroups_path(i_cgroups_path) if {
    count(i_cgroups_path) == 0
    print("allow_cgroups_path 1: true")
}

# cgroupfs format: "/path_a/path_b".
allow_cgroups_path(i_cgroups_path) if {
    print("allow_cgroups_path 2: i_cgroups_path =", i_cgroups_path)
    regex.match("^/([\\w.-]+/)*[\\w.-]+$", i_cgroups_path)
    check_directory_traversal(i_cgroups_path)
    print("allow_cgroups_path 2: true")
}

# systemd format: "[slice]:[prefix]:[name]". The Agent turns the ":" separators
# into "/" when it is running as init, so check for traversal after that
# substitution as well.
allow_cgroups_path(i_cgroups_path) if {
    print("allow_cgroups_path 3: i_cgroups_path =", i_cgroups_path)
    regex.match("^[\\w.-]+:[\\w.-]+:[\\w.-]+$", i_cgroups_path)
    check_directory_traversal(replace(i_cgroups_path, ":", "/"))
    print("allow_cgroups_path 3: true")
}

allow_sandbox_storages(i_storages) if {
    print("allow_sandbox_storages: i_storages =", i_storages)

    p_storages := policy_data.sandbox.storages
    every i_storage in i_storages {
        allow_sandbox_storage(p_storages, i_storage)
    }

    print("allow_sandbox_storages: true")
}

allow_sandbox_storage(p_storages, i_storage) if {
    print("allow_sandbox_storage: i_storage =", i_storage)

    some p_storage in p_storages
    print("allow_sandbox_storage: p_storage =", p_storage)
    i_storage == p_storage

    print("allow_sandbox_storage: true")
}

CopyFileRequest if {
    print("CopyFileRequest: input =", input)

    allow_copy_file

    print("CopyFileRequest: true")
}

allow_copy_file if {
    print("allow_copy_file regular")

    input.file_type == "Regular"
    allow_copy_file_path(input.path, "")

    print("allow_copy_file regular: true")
}

allow_copy_file if {
    print("allow_copy_file directory")

    input.file_type == "Directory"
    allow_copy_file_path(input.path, "")

    print("allow_copy_file directory: true")
}

allow_copy_file if {
    print("allow_copy_file symlink")

    input.file_type == "Symlink"
    # Symlinks are not allowed on the top-level of the shared directory, from which we mount.
    allow_copy_file_path(input.path, ".*/.+")
    # Symlinks must be normalized.
    check_directory_traversal(input.symlink_target)
    # Symlinks must be relative.
    not startswith(input.symlink_target, "/")

    print("allow_copy_file symlink: true")
}

allow_copy_file_path(path, regex_suffix) if {
    check_directory_traversal(path)

    some regex1 in policy_data.request_defaults.CopyFileRequest
    regex2 := replace(regex1, "$(sfprefix)", policy_data.common.sfprefix)
    regex3 := replace(regex2, "$(cpath)", policy_data.common.cpath)
    regex4 := replace(regex3, "$(bundle-id)", "[a-z0-9]{64}")
    regex5 := concat("", [regex4, regex_suffix])
    print("allow_copy_file_path: regex5 =", regex5)
    regex.match(regex5, path)
}

CreateSandboxRequest := {"ops": [add_sandbox_to_state], "allowed": true} if {
    print("CreateSandboxRequest: input.guest_hook_path =", input.guest_hook_path)
    count(input.guest_hook_path) == 0

    print("CreateSandboxRequest: input.kernel_modules =", input.kernel_modules)
    count(input.kernel_modules) == 0

    i_pidns := input.sandbox_pidns
    print("CreateSandboxRequest: i_pidns =", i_pidns)
    i_pidns == false
    allow_sandbox_storages(input.storages)
    allow_sandbox_hostname(input.hostname)

    state := get_state()
    not state["sandbox_created"]
    add_sandbox_to_state := state_allows("sandbox_created", true)
}

# The agent uses it for the sandbox UTS namespace and, in case the Sandbox API
# is used, for populating the /etc/hostname bind mount of every container.
allow_sandbox_hostname(i_hostname) if {
    p_hostname := policy_data.sandbox.hostname
    print("allow_sandbox_hostname: p_hostname =", p_hostname, "i_hostname =", i_hostname)
    regex.match(p_hostname, i_hostname)
}

# The legacy CopyFile policy constrained the destination, not the hosts file
# contents. Keep the sandbox identity check without depending on kubelet's
# file format. The agent chooses the destination and rejects later changes.
SetSandboxHostsRequest := {"ops": identity.ops, "allowed": true} if {
    identity := sandbox_hosts_identity
}

sandbox_hosts_identity := identity if {
    policy_data.cluster_config.runtime_api == "task"
    name := get_state_val("sandbox_name")
    namespace := get_state_val("namespace")
    identity := {"name": name, "namespace": namespace, "ops": []}
}

sandbox_hosts_identity := identity if {
    policy_data.cluster_config.runtime_api == "sandbox"
    get_state_val("sandbox_created") == true
    name := input.sandbox_name
    namespace := input.sandbox_namespace
    regex.match("^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$", namespace)
    # The generated policy has the same pod identity constraints on every container.
    identity := allow_sandbox_identity(policy_data.containers[0].OCI, name, namespace, [])
}

allow_exec(p_container, i_process) if {
    print("allow_exec: start")

    p_oci = p_container.OCI
    s_name = get_state_val("sandbox_name")
    s_namespace = get_state_val("namespace")
    allow_probe_process(p_oci.Process, i_process, s_name, s_namespace)

    print("allow_exec: true")
}

allow_interactive_exec(p_container, i_process) if {
    print("allow_interactive_exec: start")

    p_oci = p_container.OCI
    s_name = get_state_val("sandbox_name")
    s_namespace = get_state_val("namespace")
    allow_interactive_process(p_oci.Process, i_process, s_name, s_namespace)

    print("allow_interactive_exec: true")
}

get_state_container_key(p_container_idx) := key if {
    key := sprintf("p_container_%v", [p_container_idx])
}

get_state_container(container_id) := {"idx": idx, "p_container": p_container} if {
    print("get_state_container: container_id =", container_id)

    state := get_state()

    some idx, p_container in policy_data.containers
    key := get_state_container_key(idx)
    print("get_state_container: key =", key, "state =", state[key])
    state[key] == container_id

    print("get_state_container: true")
}

ExecProcessRequest if {
    print("ExecProcessRequest 1: input =", input)
    allow_exec_process_input

    some p_command in policy_data.request_defaults.ExecProcessRequest.allowed_commands
    print("ExecProcessRequest 1: p_command =", p_command)
    p_command == input.process.Args

    ret := get_state_container(input.container_id)
    allow_interactive_exec(ret.p_container, input.process)

    print("ExecProcessRequest 1: true")
}
ExecProcessRequest if {
    print("ExecProcessRequest 2: input =", input)
    allow_exec_process_input

    ret := get_state_container(input.container_id)
    p_container := ret.p_container

    some p_command in p_container.exec_commands
    print("ExecProcessRequest 2: p_command =", p_command)

    p_command == input.process.Args

    allow_exec(p_container, input.process)

    print("ExecProcessRequest 2: true")
}
ExecProcessRequest if {
    print("ExecProcessRequest 3: input =", input)
    allow_exec_process_input

    i_command = concat(" ", input.process.Args)
    print("ExecProcessRequest 3: i_command =", i_command)

    some p_regex in policy_data.request_defaults.ExecProcessRequest.regex
    print("ExecProcessRequest 3: p_regex =", p_regex)

    regex.match(p_regex, i_command)

    ret := get_state_container(input.container_id)

    allow_interactive_exec(ret.p_container, input.process)

    print("ExecProcessRequest 3: true")
}

allow_exec_process_input if {
    is_null(input.string_user)

    i_process := input.process
    count(i_process.SelinuxLabel) == 0
    count(i_process.ApparmorProfile) == 0

    print("allow_exec_process_input: true")
}

UpdateRoutesRequest if {
    print("UpdateRoutesRequest: input =", input)
    print("UpdateRoutesRequest: policy =", policy_data.request_defaults.UpdateRoutesRequest)

    i_routes := input.routes.Routes
    p_source_regex = policy_data.request_defaults.UpdateRoutesRequest.forbidden_source_regex
    p_names = policy_data.request_defaults.UpdateRoutesRequest.forbidden_device_names

    every i_route in i_routes {
        print("i_route.source =", i_route.source)
        every p_regex in p_source_regex {
            print("p_regex =", p_regex)
            not regex.match(p_regex, i_route.source)
        }

        print("i_route.device =", i_route.device)
        not i_route.device in p_names
    }

    print("UpdateRoutesRequest: true")
}

UpdateInterfaceRequest if {
    print("UpdateInterfaceRequest: input =", input)
    print("UpdateInterfaceRequest: policy =", policy_data.request_defaults.UpdateInterfaceRequest)

    i_interface := input.interface
    p_flags := policy_data.request_defaults.UpdateInterfaceRequest.allow_raw_flags

    # Typically, just IFF_NOARP is used.
    bits.and(i_interface.raw_flags, bits.negate(p_flags)) == 0

    p_names := policy_data.request_defaults.UpdateInterfaceRequest.forbidden_names

    not i_interface.name in p_names

    p_hwaddrs := policy_data.request_defaults.UpdateInterfaceRequest.forbidden_hw_addrs

    not i_interface.hwAddr in p_hwaddrs

    print("UpdateInterfaceRequest: true")
}

AddARPNeighborsRequest if {
    p_defaults := policy_data.request_defaults.AddARPNeighborsRequest
    print("AddARPNeighborsRequest: policy =", p_defaults)

    every i_neigh in input.neighbors.ARPNeighbors {
        print("AddARPNeighborsRequest: i_neigh =", i_neigh)

        not i_neigh.device in p_defaults.forbidden_device_names
        i_neigh.toIPAddress.mask == ""
        every p_cidr in p_defaults.forbidden_cidrs_regex {
            not regex.match(p_cidr, i_neigh.toIPAddress.address)
        }
        i_neigh.state in p_defaults.allowed_states
        bits.or(i_neigh.flags, 136) == 136
    }

    print("AddARPNeighborsRequest: true")
}

CloseStdinRequest if {
    policy_data.request_defaults.CloseStdinRequest == true
}

ReadStreamRequest if {
    policy_data.request_defaults.ReadStreamRequest == true
}

UpdateEphemeralMountsRequest if {
    policy_data.request_defaults.UpdateEphemeralMountsRequest == true
}

WriteStreamRequest if {
    policy_data.request_defaults.WriteStreamRequest == true
}

GetDiagnosticDataRequest if {
    policy_data.request_defaults.GetDiagnosticDataRequest == true
}

RemoveContainerRequest := {"ops": ops, "allowed": true} if {
    print("RemoveContainerRequest 1: input =", input)

    # Delete input.container_id from policy state.
    ops_builder1 := []

    ret = get_state_container(input.container_id)
    print("RemoveContainerRequest: ret =", ret)
    key := get_state_container_key(ret.idx)
    del_container := state_del_key(key)

    ops := concat_op_if_not_null(ops_builder1, del_container)

    print("RemoveContainerRequest 1: true")
}
RemoveContainerRequest := {"ops": [], "allowed": true} if {
    print("RemoveContainerRequest 2: input =", input)
    not get_state_container(input.container_id)
    print("RemoveContainerRequest 2: true")
}
