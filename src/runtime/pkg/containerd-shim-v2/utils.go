// Copyright (c) 2017 Intel Corporation
// Copyright (c) 2018 HyperHQ Inc.
//
// SPDX-License-Identifier: Apache-2.0
//

package containerdshim

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"time"

	"github.com/containerd/containerd/v2/core/mount"
	cdshim "github.com/containerd/containerd/v2/pkg/shim"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/katautils"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/oci"
	vc "github.com/kata-containers/kata-containers/src/runtime/virtcontainers"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/compatoci"
	"github.com/opencontainers/runtime-spec/specs-go"
	"github.com/sirupsen/logrus"
)

func cReap(s *service, status int, id, execid string, exitat time.Time) {
	s.ec <- exit{
		timestamp: exitat,
		pid:       s.hpid,
		status:    status,
		id:        id,
		execid:    execid,
	}
}

func cleanupContainer(ctx context.Context, sandboxID, cid, bundlePath string) error {
	shimLog.WithField("service", "cleanup").WithField("container", cid).Info("Cleanup container")

	err := vci.CleanupContainer(ctx, sandboxID, cid, true)
	if err != nil {
		shimLog.WithError(err).WithField("container", cid).Warn("failed to cleanup container")
		return err
	}

	rootfs := filepath.Join(bundlePath, "rootfs")

	if err := mount.UnmountAll(rootfs, 0); err != nil {
		shimLog.WithError(err).WithField("container", cid).Warn("failed to cleanup container rootfs")
		return err
	}

	return nil
}

func validBundle(containerID, bundlePath string) (string, error) {
	// container ID MUST be provided.
	if containerID == "" {
		return "", fmt.Errorf("Missing container ID")
	}

	// bundle path MUST be provided.
	if bundlePath == "" {
		return "", fmt.Errorf("Missing bundle path")
	}

	// bundle path MUST be valid.
	fileInfo, err := os.Stat(bundlePath)
	if err != nil {
		return "", fmt.Errorf("Invalid bundle path '%s': %s", bundlePath, err)
	}
	if !fileInfo.IsDir() {
		return "", fmt.Errorf("Invalid bundle path '%s', it should be a directory", bundlePath)
	}

	resolved, err := katautils.ResolvePath(bundlePath)
	if err != nil {
		return "", err
	}

	return resolved, nil
}

const restoreIntentAnnotation = "io.containerd.checkpoint.restore"

// restorePhaseAnnotation mirrors client.RestorePhaseAnnotation: CRI sets it on
// a trusted two-phase workload spec after the sandbox admitted the manifest
// digest. Its presence distinguishes an in-sandbox adoption from the legacy
// direct-CRI standalone restore.
const restorePhaseAnnotation = "io.containerd.restore.phase"

func isVMRestoreSpec(ociSpec specs.Spec) bool {
	return ociSpec.Annotations[restoreIntentAnnotation] == "true"
}

// shouldRouteToSandbox reports whether a workload task must join its sandbox's
// shared shim socket. A spec carrying the VM-restore marker WITHOUT a trusted
// phase annotation is a standalone VM restore even when its CRI annotations
// say pod-container: containerd routes such tasks to a fresh shim by clearing
// opts.SandboxID, and re-routing here would hand the restore back to the
// sandbox shim, whose cold VM can never satisfy ValidateRestoreSource (run-5
// rerun evidence). A trusted two-phase workload restore instead runs inside
// the phase-1 restored sandbox's shim (the VM already holds the workload, and
// the create dispatch adopts it), so it keeps ordinary sandbox routing.
func shouldRouteToSandbox(containerType vc.ContainerType, ociSpec specs.Spec) bool {
	if containerType != vc.PodContainer {
		return false
	}
	if !isVMRestoreSpec(ociSpec) {
		return true
	}
	_, trustedPhase := ociSpec.Annotations[restorePhaseAnnotation]
	return trustedPhase
}

func getAddress(ctx context.Context, bundlePath, address, id string) (string, error) {
	var err error

	// Checks the MUST and MUST NOT from OCI runtime specification
	if bundlePath, err = validBundle(id, bundlePath); err != nil {
		return "", err
	}

	ociSpec, err := compatoci.ParseConfigJSON(bundlePath)
	if err != nil {
		return "", err
	}

	containerType, err := oci.ContainerType(ociSpec)
	if err != nil {
		return "", err
	}

	if shouldRouteToSandbox(containerType, ociSpec) {
		sandboxID, err := oci.SandboxID(ociSpec)
		if err != nil {
			return "", err
		}
		shimLog.WithFields(logrus.Fields{
			"phase":         "start-address",
			"container":     id,
			"containerType": containerType,
			"sandbox":       sandboxID,
			"address":       address,
		}).Info("routing workload shim to sandbox TTRPC address")
		address, err := cdshim.SocketAddress(ctx, address, sandboxID, false)
		if err != nil {
			return "", err
		}
		return address, nil
	}

	return "", nil
}

func noNeedForOutput(detach bool, tty bool) bool {
	return detach && tty
}
