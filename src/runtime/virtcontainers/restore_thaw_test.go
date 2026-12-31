// Copyright (c) 2026 Bocloud
// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"context"
	"os"
	"path/filepath"
	"testing"

	"github.com/kata-containers/kata-containers/src/runtime/pkg/device/config"
	deviceManager "github.com/kata-containers/kata-containers/src/runtime/pkg/device/manager"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
	"github.com/stretchr/testify/assert"
)

// restoreThawAgent records which guest containers were resumed so a restoreVM
// test can assert the frozen-in-snapshot workload is thawed before
// personalization execs join its cgroup.
type restoreThawAgent struct {
	*restoreTrackingAgent
	resumedGuestIDs []string
}

func (a *restoreThawAgent) resumeContainer(ctx context.Context, sandbox *Sandbox, c Container) error {
	a.resumedGuestIDs = append(a.resumedGuestIDs, c.agentContainerID())
	return nil
}

// restoreThawSandbox is the smallest sandbox that reaches the thaw loop:
// restoreVM with a DisableNewNetwork network, no rootfs diffs, and a mock
// hypervisor that accepts the restore target. source is the RestoreSource
// recorded in the checkpoint config.dump.
func restoreThawSandbox(t *testing.T, source *RestoreSource, agent agent) *Sandbox {
	assert := assert.New(t)

	dir := t.TempDir()
	assert.NoError(os.WriteFile(filepath.Join(dir, "memory"), []byte("memory"), 0o600))
	assert.NoError(os.WriteFile(filepath.Join(dir, "state"), []byte("state"), 0o600))

	network, err := NewNetwork(&NetworkConfig{DisableNewNetwork: true})
	assert.NoError(err)

	store := &mockPersistDriver{}
	s := &Sandbox{
		ctx:        context.Background(),
		id:         testSandboxID,
		agent:      agent,
		hypervisor: &restoreTrackingHypervisor{mockHypervisor: &mockHypervisor{}},
		network:    network,
		store:      store,
		devManager: deviceManager.NewDeviceManager(config.VirtioSCSI, false, "", 0, nil),
		containers: make(map[string]*Container),
		state: types.SandboxState{
			BlockIndexMap: make(map[int]struct{}),
		},
		config: &SandboxConfig{
			HypervisorType:   FirecrackerHypervisor,
			HypervisorConfig: HypervisorConfig{MemorySize: 1},
			RestoreConfig: &VMRestoreConfig{
				SourcePath:             dir,
				PendingWorkloadGuestID: "checkpoint-workload",
				Source:                 source,
				DeferWorkloadAdoption:  true,
			},
			Containers: []ContainerConfig{{ID: testContainerID}},
		},
	}
	return s
}

// The source guest was paused before the snapshot: its cgroup is FROZEN in
// restored guest memory. restoreVM must thaw it (agent ResumeContainer) even
// on the deferred-adoption path, before personalizeRestoredGuest execs into
// the workload container. The stub container's guestID is the infra guest, so
// the resume must target Source.Workload.GuestID specifically.
func TestRestoreVMThawsFrozenSourceWorkloadBeforePersonalization(t *testing.T) {
	assert := assert.New(t)
	agent := &restoreThawAgent{restoreTrackingAgent: &restoreTrackingAgent{mockAgent: &mockAgent{}}}
	source := &RestoreSource{
		SandboxID: testSandboxID,
		Infra:     RestoreGuest{GuestID: testSandboxID, InitExecToken: testSandboxID},
		Workload:  RestoreGuest{GuestID: "checkpoint-workload", InitExecToken: "checkpoint-workload"},
	}
	s := restoreThawSandbox(t, source, agent)

	err := s.restoreVM(context.Background(), nil)
	assert.NoError(err)
	assert.Equal([]string{"checkpoint-workload"}, agent.resumedGuestIDs)
}

// Without a source declaration (standalone restore) the existing behavior
// resumes the reconstructed containers; nothing to locate the workload by.
func TestRestoreVMResumeSkippedWithoutSource(t *testing.T) {
	assert := assert.New(t)
	agent := &restoreThawAgent{restoreTrackingAgent: &restoreTrackingAgent{mockAgent: &mockAgent{}}}
	s := restoreThawSandbox(t, nil, agent)

	err := s.restoreVM(context.Background(), nil)
	assert.NoError(err)
	assert.Empty(agent.resumedGuestIDs)
}
