// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"testing"

	deviceManager "github.com/kata-containers/kata-containers/src/runtime/pkg/device/manager"
	persistapi "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/persist/api"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/annotations"
	"github.com/stretchr/testify/require"
)

func restoreSourceConfig(t *testing.T) *VMRestoreConfig {
	t.Helper()
	var config VMRestoreConfig
	require.NoError(t, json.Unmarshal([]byte(`{
		"DeferWorkloadAdoption":true,
		"PendingWorkloadGuestID":"old-workload",
		"Source":{"sandbox_id":"old-sandbox",
			"infra":{"guest_id":"old-infra","init_exec_token":"infra-init"},
			"workload":{"guest_id":"old-workload","init_exec_token":"workload-init"}}
	}`), &config))
	return &config
}

func TestRestoreSourceCheckpointExportsRuntimeIdentity(t *testing.T) {
	for _, restored := range []bool{false, true} {
		t.Run(fmt.Sprint(restored), func(t *testing.T) {
			infraConfig := &ContainerConfig{ID: "host-infra", Annotations: map[string]string{annotations.ContainerTypeKey: string(PodSandbox)}}
			workloadConfig := &ContainerConfig{ID: "host-workload", Annotations: map[string]string{annotations.ContainerTypeKey: string(PodContainer)}}
			s := &Sandbox{id: "host-sandbox", config: &SandboxConfig{}, containers: map[string]*Container{}}
			s.containers[infraConfig.ID] = &Container{id: infraConfig.ID, config: infraConfig, process: Process{Token: "infra-init"}}
			s.containers[workloadConfig.ID] = &Container{id: workloadConfig.ID, config: workloadConfig, process: Process{Token: "workload-init"}}
			wantSandbox, wantInfra, wantWorkload := "host-sandbox", "host-infra", "host-workload"
			if restored {
				var state persistapi.SandboxState
				require.NoError(t, json.Unmarshal([]byte(`{"GuestSandboxID":"old-sandbox"}`), &state))
				s.loadState(state)
				s.containers[infraConfig.ID].guestID = "old-infra"
				s.containers[workloadConfig.ID].guestID = "old-workload"
				wantSandbox, wantInfra, wantWorkload = "old-sandbox", "old-infra", "old-workload"
			}
			provider, ok := interface{}(s).(interface {
				GetRestoreSource(string) (*RestoreSource, error)
			})
			require.True(t, ok, "sandbox must export authoritative guest and init identities")
			source, err := provider.GetRestoreSource(workloadConfig.ID)
			require.NoError(t, err)
			require.Equal(t, &RestoreSource{SandboxID: wantSandbox, Infra: RestoreGuest{GuestID: wantInfra, InitExecToken: "infra-init"}, Workload: RestoreGuest{GuestID: wantWorkload, InitExecToken: "workload-init"}}, source)
			// A two-role manifest cannot describe additional guest workloads.
			s.containers["extra"] = &Container{id: "extra", config: workloadConfig, process: Process{Token: "extra-init"}}
			_, err = provider.GetRestoreSource(workloadConfig.ID)
			require.Error(t, err)
		})
	}
}

func TestRestoreSourceAdoptionChecksPersistedIdentity(t *testing.T) {
	for _, field := range []string{"complete", "sandbox", "infra", "infra-init", "workload", "workload-init", "missing-pending-init"} {
		t.Run(field, func(t *testing.T) {
			s := &Sandbox{containers: map[string]*Container{
				"new-infra": {id: "new-infra", guestID: "old-infra", config: &ContainerConfig{Annotations: map[string]string{annotations.ContainerTypeKey: string(PodSandbox)}}, process: Process{Token: "infra-init"}},
			}}
			var persisted persistapi.SandboxState
			require.NoError(t, json.Unmarshal([]byte(`{"GuestSandboxID":"old-sandbox","PendingWorkloadGuestID":"old-workload","PendingWorkloadInitExecToken":"workload-init"}`), &persisted))
			s.loadState(persisted)
			source := restoreSourceConfig(t).Source
			switch field {
			case "sandbox":
				source.SandboxID = "other-sandbox"
			case "infra":
				source.Infra.GuestID = "other-infra"
			case "infra-init":
				source.Infra.InitExecToken = "other-init"
			case "workload":
				source.Workload.GuestID = "other-workload"
			case "workload-init":
				source.Workload.InitExecToken = "other-init"
			case "missing-pending-init":
				s.pendingWorkloadInitExecToken = ""
			}
			validator, ok := interface{}(s).(interface {
				ValidateRestoreSource(*RestoreSource) error
			})
			require.True(t, ok, "phase two must validate source against persisted VM identity")
			err := validator.ValidateRestoreSource(source)
			if field == "complete" {
				require.NoError(t, err)
			} else {
				require.ErrorContains(t, err, "source identity")
			}
		})
	}
}

func TestRestoreSourceVMRetainsPendingInit(t *testing.T) {
	config := restoreSourceConfig(t)
	config.SourcePath = t.TempDir()
	for _, name := range []string{"memory", "state"} {
		require.NoError(t, os.WriteFile(filepath.Join(config.SourcePath, name), []byte(name), 0o600))
	}
	network, err := NewNetwork(&NetworkConfig{DisableNewNetwork: true})
	require.NoError(t, err)
	store := &mockPersistDriver{}
	s := &Sandbox{
		ctx: context.Background(), id: "new-sandbox", store: store,
		config:     &SandboxConfig{HypervisorType: FirecrackerHypervisor, RestoreConfig: config, Containers: []ContainerConfig{{ID: "new-infra"}}},
		containers: make(map[string]*Container), network: network,
		hypervisor: &restoreTrackingHypervisor{mockHypervisor: &mockHypervisor{}},
		agent:      &restoreTrackingAgent{mockAgent: &mockAgent{}},
		devManager: deviceManager.NewDeviceManager("", false, "", 0, nil),
	}
	require.NoError(t, s.restoreVM(context.Background(), nil))
	adopted, err := s.AdoptRestoredContainer(context.Background(), ContainerConfig{ID: "new-workload"}, "old-workload")
	require.NoError(t, err)
	require.Equal(t, "workload-init", adopted.Process().Token)
}

func TestRestoreSourceRejectsIncompleteBeforeVMStart(t *testing.T) {
	for _, source := range []string{
		`{"sandbox_id":"old","infra":{"guest_id":"infra"},"workload":{"guest_id":"workload","init_exec_token":"init"}}`,
		`{"sandbox_id":"old","infra":{"guest_id":"same","init_exec_token":"infra-init"},"workload":{"guest_id":"same","init_exec_token":"workload-init"}}`,
		`{"sandbox_id":"old","infra":{"guest_id":"infra","init_exec_token":"infra-init"},"workload":{"guest_id":"conflicting-workload","init_exec_token":"workload-init"}}`,
	} {
		t.Run(source, func(t *testing.T) {
			var config VMRestoreConfig
			require.NoError(t, json.Unmarshal([]byte(`{"DeferWorkloadAdoption":true,"PendingWorkloadGuestID":"workload","Source":`+source+`}`), &config))
			hypervisor := &restoreTrackingHypervisor{mockHypervisor: &mockHypervisor{}}
			s := &Sandbox{config: &SandboxConfig{HypervisorType: FirecrackerHypervisor, RestoreConfig: &config}, hypervisor: hypervisor}
			err := s.restoreVM(context.Background(), nil)
			require.ErrorContains(t, err, "source identity")
			require.Zero(t, hypervisor.restoreTargetCalls)
		})
	}
}

func TestRestoreSourceInfraUsesSeparateGuestAndInitIdentity(t *testing.T) {
	s := &Sandbox{
		ctx: context.Background(), id: "new-sandbox", store: &mockPersistDriver{},
		config:     &SandboxConfig{Containers: []ContainerConfig{{ID: "new-infra"}}, RestoreConfig: restoreSourceConfig(t)},
		containers: make(map[string]*Container),
	}
	require.NoError(t, s.restoreContainerStates())
	infra := s.containers["new-infra"]
	require.Equal(t, "new-infra", infra.ID())
	require.Equal(t, "old-infra", infra.agentContainerID())
	require.Equal(t, "infra-init", infra.Process().Token)
}

func TestRestoreSourceAdoptionPreservesPendingInitAcrossReload(t *testing.T) {
	network, err := NewNetwork(&NetworkConfig{DisableNewNetwork: true})
	require.NoError(t, err)
	s := &Sandbox{
		ctx: context.Background(), id: "new-sandbox", store: &mockPersistDriver{},
		config:     &SandboxConfig{RestoreConfig: restoreSourceConfig(t)},
		containers: make(map[string]*Container), hypervisor: &mockHypervisor{}, network: network,
		devManager: deviceManager.NewDeviceManager("", false, "", 0, nil),
	}
	// Exercise the persisted schema without depending on a new Go field merely
	// existing: losing this token on reload must break the adopted process.
	var persisted persistapi.SandboxState
	require.NoError(t, json.Unmarshal([]byte(`{"PendingWorkloadGuestID":"old-workload","PendingWorkloadInitExecToken":"workload-init"}`), &persisted))
	s.loadState(persisted)
	adopted, err := s.AdoptRestoredContainer(context.Background(), ContainerConfig{ID: "new-workload"}, "old-workload")
	require.NoError(t, err)
	require.Equal(t, "new-workload", adopted.ID())
	require.Equal(t, "old-workload", adopted.(*Container).agentContainerID())
	require.Equal(t, "workload-init", adopted.Process().Token)
	store := s.store.(*mockPersistDriver)
	require.Equal(t, "workload-init", store.lastContainerStates["new-workload"].Process.Token)
	raw, err := json.Marshal(store.lastSandboxState)
	require.NoError(t, err)
	var saved map[string]interface{}
	require.NoError(t, json.Unmarshal(raw, &saved))
	require.Equal(t, "workload-init", saved["PendingWorkloadInitExecToken"])
}
