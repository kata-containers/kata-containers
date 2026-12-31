// Copyright (c) 2018 Intel Corporation
// Copyright (c) 2018 HyperHQ Inc.
// Copyright (c) 2021 Adobe Inc.
//
// SPDX-License-Identifier: Apache-2.0
//

package katautils

import (
	"context"
	"fmt"
	"os"
	"strconv"
	"strings"

	"github.com/kata-containers/kata-containers/src/runtime/pkg/katautils/katatrace"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/oci"
	vc "github.com/kata-containers/kata-containers/src/runtime/virtcontainers"
	vf "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/factory"
	vcAnnotations "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/annotations"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/utils"
	specs "github.com/opencontainers/runtime-spec/specs-go"
)

// createTracingTags defines tags for the trace span
var createTracingTags = map[string]string{
	"source":    "runtime",
	"package":   "katautils",
	"subsystem": "sandbox",
}

// GetKernelParamsFunc use a variable to allow tests to modify its value
var GetKernelParamsFunc = getKernelParams

var systemdKernelParam = []vc.Param{
	{
		Key:   "systemd.unit",
		Value: systemdUnitName,
	},
	{
		Key:   "systemd.mask",
		Value: "systemd-networkd.service",
	},
	{
		Key:   "systemd.mask",
		Value: "systemd-networkd.socket",
	},
}

func getKernelParams(needSystemd, trace bool) []vc.Param {
	p := []vc.Param{}

	if needSystemd {
		p = append(p, systemdKernelParam...)
	}

	return p
}

func needSystemd(config vc.HypervisorConfig) bool {
	return config.ImagePath != ""
}

// HandleFactory  set the factory
func HandleFactory(ctx context.Context, vci vc.VC, runtimeConfig *oci.RuntimeConfig) {
	if !runtimeConfig.FactoryConfig.Template && runtimeConfig.FactoryConfig.VMCacheNumber == 0 {
		return
	}
	factoryConfig := vf.Config{
		Template:        runtimeConfig.FactoryConfig.Template,
		TemplatePath:    runtimeConfig.FactoryConfig.TemplatePath,
		VMCache:         runtimeConfig.FactoryConfig.VMCacheNumber > 0,
		VMCacheEndpoint: runtimeConfig.FactoryConfig.VMCacheEndpoint,
		VMConfig: vc.VMConfig{
			HypervisorType:   runtimeConfig.HypervisorType,
			HypervisorConfig: runtimeConfig.HypervisorConfig,
			AgentConfig:      runtimeConfig.AgentConfig,
		},
	}

	kataUtilsLogger.WithField("factory", factoryConfig).Info("load vm factory")

	f, err := vf.NewFactory(ctx, factoryConfig, true)
	if err != nil {
		kataUtilsLogger.WithError(err).Warn("load vm factory failed, will use direct boot")
		return
	}

	vci.SetFactory(ctx, f)
}

// SetEphemeralStorageType sets the mount type to 'ephemeral'
// if the mount source path is provisioned by k8s for ephemeral storage.
// For the given pod ephemeral volume is created only once
// backed by tmpfs inside the VM. For successive containers
// of the same pod the already existing volume is reused.
func SetEphemeralStorageType(ociSpec specs.Spec, disableGuestEmptyDir bool, emptyDirMode string) specs.Spec {
	for idx, mnt := range ociSpec.Mounts {
		if vc.IsTmpFSEmptyDir(mnt.Source) {
			ociSpec.Mounts[idx].Type = vc.KataEphemeralDevType
		} else if vc.IsNonTmpFSEmptyDir(mnt.Source) {
			// Among non-tmpfs emptyDirs:
			// * Only hugepage-backed emptyDirs should always be
			//   local to the guest and recreated inside it.
			// * For disk-backed emptyDirs, that decision is driven by
			//   disableGuestEmptyDir and emptyDirMode.
			if vc.IsHugePageEmptyDir(mnt.Source) {
				ociSpec.Mounts[idx].Type = vc.KataLocalDevType
			} else if !disableGuestEmptyDir &&
				emptyDirMode != vc.EmptyDirModeVirtioBlkEncrypted &&
				emptyDirMode != vc.EmptyDirModeVirtioBlkPlain {
				ociSpec.Mounts[idx].Type = vc.KataLocalDevType
			}
		}
	}
	return ociSpec
}

// CreateSandbox create a sandbox container
func CreateSandbox(ctx context.Context, vci vc.VC, ociSpec specs.Spec, runtimeConfig oci.RuntimeConfig, rootFs vc.RootFs,
	containerID, bundlePath string, disableOutput, systemdCgroup bool, restoreConfig *vc.VMRestoreConfig) (_ vc.VCSandbox, _ vc.Process, err error) {
	span, ctx := katatrace.Trace(ctx, nil, "CreateSandbox", createTracingTags)
	katatrace.AddTags(span, "container_id", containerID)
	defer span.End()

	sandboxConfig, err := oci.SandboxConfig(ociSpec, runtimeConfig, bundlePath, containerID, disableOutput, systemdCgroup)
	if err != nil {
		if restoreConfig != nil {
			return nil, vc.Process{}, fmt.Errorf("restore OCI sandbox configuration failed: %w", err)
		}
		return nil, vc.Process{}, err
	}

	// setup shared path in hypervisor config:
	sandboxConfig.HypervisorConfig.SharedPath = vc.GetSharePath(containerID)
	sandboxConfig.RestoreConfig = restoreConfig

	if err := checkForFIPS(&sandboxConfig); err != nil {
		return nil, vc.Process{}, err
	}

	if !rootFs.Mounted && len(sandboxConfig.Containers) == 1 {
		if rootFs.Source != "" && !vc.HasOptionPrefix(rootFs.Options, vc.VirtualVolumePrefix) && !vc.IsErofsRootFS(rootFs) {
			realPath, err := ResolvePath(rootFs.Source)
			if err != nil {
				if restoreConfig != nil {
					return nil, vc.Process{}, fmt.Errorf("restore rootfs source resolution failed for %s: %w", rootFs.Source, err)
				}
				return nil, vc.Process{}, err
			}
			rootFs.Source = realPath
		}
		sandboxConfig.Containers[0].RootFs = rootFs
	}

	// Docker 26+ may set up networking before task creation instead of using
	// prestart hooks. The netns path is not in the OCI spec but can be
	// discovered from Docker's libnetwork hook args which contain the sandbox
	// ID that maps to /var/run/docker/netns/<sandbox_id>.
	if sandboxConfig.NetworkConfig.NetworkID == "" && !sandboxConfig.NetworkConfig.DisableNewNetwork {
		if dockerNetns := utils.DockerNetnsPath(&ociSpec); dockerNetns != "" {
			sandboxConfig.NetworkConfig.NetworkID = dockerNetns
			kataUtilsLogger.WithField("netns", dockerNetns).Info("discovered Docker network namespace from hook args")
		}
	}

	// A live checkpoint retains the source sandbox's network namespace path,
	// which can point into /proc after the source sandbox process has exited.
	// The restored VM needs a fresh host-side namespace owned by the new task.
	if restoreConfig != nil && sandboxConfig.NetworkConfig.NetworkID != "" {
		if _, statErr := os.Stat(sandboxConfig.NetworkConfig.NetworkID); os.IsNotExist(statErr) {
			kataUtilsLogger.WithField("netns", sandboxConfig.NetworkConfig.NetworkID).Warn("restore source network namespace is unavailable; creating a new namespace")
			sandboxConfig.NetworkConfig.NetworkID = ""
		}
	}

	// Important to create the network namespace before the sandbox is
	// created, because it is not responsible for the creation of the
	// netns if it does not exist.
	if err := SetupNetworkNamespace(&sandboxConfig.NetworkConfig); err != nil {
		if restoreConfig != nil {
			return nil, vc.Process{}, fmt.Errorf("restore network namespace setup failed: %w", err)
		}
		return nil, vc.Process{}, err
	}

	defer func() {
		// cleanup netns if kata creates it
		ns := sandboxConfig.NetworkConfig
		if err != nil && ns.NetworkCreated {
			if ex := cleanupNetNS(ns.NetworkID); ex != nil {
				kataUtilsLogger.WithField("id", ns.NetworkID).WithError(ex).Warn("failed to cleanup network")
			}
		}
	}()

	if ociSpec.Annotations == nil {
		ociSpec.Annotations = make(map[string]string)
	}
	ociSpec.Annotations["nerdctl/network-namespace"] = sandboxConfig.NetworkConfig.NetworkID
	sandboxConfig.Annotations["nerdctl/network-namespace"] = ociSpec.Annotations["nerdctl/network-namespace"]

	// The value of this annotation is sent to the sandbox using SetPolicy.
	delete(ociSpec.Annotations, vcAnnotations.Policy)
	delete(sandboxConfig.Annotations, vcAnnotations.Policy)

	// The value of this annotation is sent to the sandbox using init data.
	delete(ociSpec.Annotations, vcAnnotations.Initdata)
	delete(sandboxConfig.Annotations, vcAnnotations.Initdata)

	sandbox, err := vci.CreateSandbox(ctx, sandboxConfig, func(ctx context.Context) error {
		// Run pre-start OCI hooks, in the runtime namespace.
		if err := PreStartHooks(ctx, ociSpec, containerID, bundlePath); err != nil {
			return err
		}

		// Run create runtime OCI hooks, in the runtime namespace.
		if err := CreateRuntimeHooks(ctx, ociSpec, containerID, bundlePath); err != nil {
			return err
		}

		return nil
	})
	if err != nil {
		if restoreConfig != nil {
			return nil, vc.Process{}, fmt.Errorf("restore virtcontainers sandbox creation failed: %w", err)
		}
		return nil, vc.Process{}, err
	}

	sid := sandbox.ID()
	kataUtilsLogger = kataUtilsLogger.WithField("sandbox", sid)
	katatrace.AddTags(span, "sandbox_id", sid)

	containers := sandbox.GetAllContainers()
	if len(containers) != 1 {
		return nil, vc.Process{}, fmt.Errorf("BUG: Container list from sandbox is wrong, expecting only one container, found %d containers", len(containers))
	}

	return sandbox, containers[0].Process(), nil
}

var procFIPS = "/proc/sys/crypto/fips_enabled"

func checkForFIPS(sandboxConfig *vc.SandboxConfig) error {
	content, err := os.ReadFile(procFIPS)
	if err != nil {
		// In case file cannot be found or read, simply return
		return nil
	}

	enabled, err := strconv.Atoi(strings.Trim(string(content), "\n\t "))
	if err != nil {
		// Unexpected format, ignore and simply return early
		return nil
	}

	if enabled == 1 {
		param := vc.Param{
			Key:   "fips",
			Value: "1",
		}

		if err := sandboxConfig.HypervisorConfig.AddKernelParam(param); err != nil {
			return fmt.Errorf("Error enabling fips mode : %v", err)
		}
	}

	return nil
}

// AdoptRestoredContainer builds the host-side container configuration from OCI
// and binds it to a workload already present in the restored guest.
func AdoptRestoredContainer(ctx context.Context, sandbox vc.VCSandbox, ociSpec specs.Spec, containerID, bundlePath string, disableOutput bool, guestID string) (vc.Process, error) {
	delete(ociSpec.Annotations, vcAnnotations.Policy)
	delete(ociSpec.Annotations, vcAnnotations.Initdata)

	contConfig, err := oci.ContainerConfig(ociSpec, bundlePath, containerID, disableOutput)
	if err != nil {
		return vc.Process{}, err
	}
	c, err := sandbox.AdoptRestoredContainer(ctx, contConfig, guestID)
	if err != nil {
		return vc.Process{}, err
	}
	return c.Process(), nil
}

// CreateContainer create a container
func CreateContainer(ctx context.Context, sandbox vc.VCSandbox, ociSpec specs.Spec, rootFs vc.RootFs, containerID, bundlePath string, disableOutput bool, disableGuestEmptyDir bool) (vc.Process, error) {
	var c vc.VCContainer

	span, ctx := katatrace.Trace(ctx, nil, "CreateContainer", createTracingTags)
	katatrace.AddTags(span, "container_id", containerID)
	defer span.End()

	// The value of this annotation is sent to the sandbox using SetPolicy.
	delete(ociSpec.Annotations, vcAnnotations.Policy)

	// The value of this annotation is sent to the sandbox using init data.
	delete(ociSpec.Annotations, vcAnnotations.Initdata)

	emptyDirMode := sandbox.Status().EmptyDirMode
	ociSpec = SetEphemeralStorageType(ociSpec, disableGuestEmptyDir, emptyDirMode)

	contConfig, err := oci.ContainerConfig(ociSpec, bundlePath, containerID, disableOutput)
	if err != nil {
		return vc.Process{}, err
	}

	if !rootFs.Mounted {
		if rootFs.Source != "" && !vc.IsNydusRootFSType(rootFs.Type) && !vc.IsErofsRootFS(rootFs) {
			realPath, err := ResolvePath(rootFs.Source)
			if err != nil {
				return vc.Process{}, err
			}
			rootFs.Source = realPath
		}
		contConfig.RootFs = rootFs
	}
	sandboxID, err := oci.SandboxID(ociSpec)
	if err != nil {
		return vc.Process{}, err
	}

	katatrace.AddTags(span, "sandbox_id", sandboxID)

	c, err = sandbox.CreateContainer(ctx, contConfig)
	if err != nil {
		return vc.Process{}, err
	}

	hid, err := sandbox.GetHypervisorPid()
	if err != nil {
		return vc.Process{}, err
	}
	ctx = context.WithValue(ctx, vc.HypervisorPidKey{}, hid)

	err = EnterNetNS(sandbox.GetNetNs(), func() error {
		// Run pre-start OCI hooks, in the runtime namespace.
		if err := PreStartHooks(ctx, ociSpec, containerID, bundlePath); err != nil {
			return err
		}

		// Run create runtime OCI hooks, in the runtime namespace.
		if err := CreateRuntimeHooks(ctx, ociSpec, containerID, bundlePath); err != nil {
			return err
		}

		return nil
	})
	if err != nil {
		return vc.Process{}, err
	}

	return c.Process(), nil
}
