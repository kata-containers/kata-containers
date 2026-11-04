// Copyright (c) 2017 Intel Corporation
// Copyright (c) 2018 HyperHQ Inc.
//
// SPDX-License-Identifier: Apache-2.0
//

package containerdshim

import (
	"fmt"
	"os"
	"path"
	"testing"

	"github.com/opencontainers/runtime-spec/specs-go"
	"github.com/stretchr/testify/assert"

	ktu "github.com/kata-containers/kata-containers/src/runtime/pkg/katatestutils"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/oci"
	vc "github.com/kata-containers/kata-containers/src/runtime/virtcontainers"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/vcmock"
	"github.com/pkg/errors"
)

const (
	TestID = "container_test"

	testFileMode = os.FileMode(0640)

	testSandboxID   = "777-77-77777777"
	testContainerID = "42"

	testContainerTypeAnnotation = "io.kubernetes.cri.container-type"
	testSandboxIDAnnotation     = "io.kubernetes.cri.sandbox-id"
	testContainerTypeSandbox    = "sandbox"
	testContainerTypeContainer  = "container"
)

var (
	// package variables set by calling TestMain()
	tc ktu.TestConstraint
)

// testingImpl is a concrete mock RVC implementation used for testing
var testingImpl = &vcmock.VCMock{}

func init() {
	fmt.Printf("INFO: running as actual user %v (effective %v), actual group %v (effective %v)\n",
		os.Getuid(), os.Geteuid(), os.Getgid(), os.Getegid())

	fmt.Printf("INFO: switching to fake virtcontainers implementation for testing\n")
	vci = testingImpl

	tc = ktu.NewTestConstraint(false)

	// disable shim management server.
	// all tests are not using this, so just set it to nil
	defaultStartManagementServerFunc = nil
}

func createEmptyFile(path string) (err error) {
	return os.WriteFile(path, []byte(""), testFileMode)
}

// newTestHypervisorConfig creaets a new virtcontainers
// HypervisorConfig, ensuring that the required resources are also
// created.
//
// Note: no parameter validation in case caller wishes to create an invalid
// object.
func newTestHypervisorConfig(dir string, create bool) (vc.HypervisorConfig, error) {
	kernelPath := path.Join(dir, "kernel")
	imagePath := path.Join(dir, "image")
	hypervisorPath := path.Join(dir, "hypervisor")

	if create {
		for _, file := range []string{kernelPath, imagePath, hypervisorPath} {
			err := createEmptyFile(file)
			if err != nil {
				return vc.HypervisorConfig{}, err
			}
		}
	}

	return vc.HypervisorConfig{
		KernelPath:            kernelPath,
		ImagePath:             imagePath,
		HypervisorPath:        hypervisorPath,
		HypervisorMachineType: "q35",
	}, nil
}

// newTestRuntimeConfig creates a new RuntimeConfig
func newTestRuntimeConfig(dir string, create bool) (oci.RuntimeConfig, error) {
	if dir == "" {
		return oci.RuntimeConfig{}, errors.New("BUG: need directory")
	}

	hypervisorConfig, err := newTestHypervisorConfig(dir, create)
	if err != nil {
		return oci.RuntimeConfig{}, err
	}

	return oci.RuntimeConfig{
		HypervisorType:   vc.QemuHypervisor,
		HypervisorConfig: hypervisorConfig,
	}, nil
}

func TestIsVMRestoreSpec(t *testing.T) {
	assert.False(t, isVMRestoreSpec(specs.Spec{}))
	assert.False(t, isVMRestoreSpec(specs.Spec{Annotations: map[string]string{restoreIntentAnnotation: "false"}}))
	assert.True(t, isVMRestoreSpec(specs.Spec{Annotations: map[string]string{restoreIntentAnnotation: "true"}}))
}

func TestPodContainersAlwaysRouteToSandboxShim(t *testing.T) {
	assert.True(t, shouldRouteToSandbox(vc.PodContainer, specs.Spec{}))
	assert.False(t, shouldRouteToSandbox(vc.PodSandbox, specs.Spec{}))
	assert.False(t, shouldRouteToSandbox(vc.SingleContainer, specs.Spec{}))
}

// Run-5 evidence (21-rerun2-routing-proof.json): containerd routes a legacy
// VM checkpoint restore task to a fresh shim by clearing opts.SandboxID, but
// the shim binary's own StartShim->getAddress re-routed the pod-container spec
// back to the sandbox socket, handing the task to the sandbox shim, whose cold
// VM can never satisfy ValidateRestoreSource. The VM-restore marker on the
// spec means the task is a standalone VM restore regardless of its CRI
// container-type annotation; it must not join a sandbox socket.
func TestVMRestoreMarkerSuppressesSandboxRouting(t *testing.T) {
	marked := specs.Spec{Annotations: map[string]string{restoreIntentAnnotation: "true"}}
	assert.False(t, shouldRouteToSandbox(vc.PodContainer, marked))
	// Only the exact marker value means a VM restore; anything else keeps
	// ordinary pod-container routing to the sandbox shim.
	assert.True(t, shouldRouteToSandbox(vc.PodContainer, specs.Spec{Annotations: map[string]string{restoreIntentAnnotation: "false"}}))
}

// A trusted two-phase workload restore (containerd WithTrustedVMRestore) carries
// io.containerd.restore.phase=workload on its spec, set by CRI after the sandbox
// admitted the manifest digest. It runs INSIDE the restored sandbox's shim: the
// phase-1 VM already holds the workload, and the create dispatch must adopt it.
// Only the legacy direct-CRI restore (no phase marker) runs standalone.
func TestTrustedPhaseTwoWorkloadRoutesToSandboxShim(t *testing.T) {
	trusted := specs.Spec{Annotations: map[string]string{
		restoreIntentAnnotation:  "true",
		restorePhaseAnnotation:   "workload",
	}}
	assert.True(t, shouldRouteToSandbox(vc.PodContainer, trusted))
	// A phase marker on a non-restore spec is meaningless for routing.
	phaseOnly := specs.Spec{Annotations: map[string]string{restorePhaseAnnotation: "workload"}}
	assert.True(t, shouldRouteToSandbox(vc.PodContainer, phaseOnly))
}

func TestNoNeedForOutput(t *testing.T) {
	assert := assert.New(t)

	testCases := []struct {
		detach bool
		tty    bool
		result bool
	}{
		{
			detach: true,
			tty:    true,
			result: true,
		},
		{
			detach: false,
			tty:    true,
			result: false,
		},
		{
			detach: true,
			tty:    false,
			result: false,
		},
		{
			detach: false,
			tty:    false,
			result: false,
		},
	}

	for i := range testCases {
		result := noNeedForOutput(testCases[i].detach, testCases[i].tty)
		assert.Equal(testCases[i].result, result)
	}
}
