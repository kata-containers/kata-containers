// Copyright (c) 2019 Huawei Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

package virtcontainers

import (
	"context"
	"os"
	"testing"

	"github.com/kata-containers/kata-containers/src/runtime/pkg/device/config"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/device/manager"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/persist"
	persistapi "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/persist/api"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
	"github.com/stretchr/testify/assert"
)

func TestHypervisorConfigCPUTemplatePersistenceMapping(t *testing.T) {
	const cpuTemplate = "T2"
	sandbox := Sandbox{config: &SandboxConfig{
		HypervisorConfig: HypervisorConfig{
			CPUFeatures: "pmu=off",
			CPUTemplate: cpuTemplate,
		},
	}}
	var state persistapi.SandboxState

	sandbox.dumpConfig(&state)
	assert.Equal(t, "pmu=off", state.Config.HypervisorConfig.CPUFeatures)
	assert.Equal(t, cpuTemplate, state.Config.HypervisorConfig.CPUTemplate)

	loaded := HypervisorConfig{
		CPUFeatures: state.Config.HypervisorConfig.CPUFeatures,
		CPUTemplate: state.Config.HypervisorConfig.CPUTemplate,
	}
	assert.Equal(t, "pmu=off", loaded.CPUFeatures)
	assert.Equal(t, cpuTemplate, loaded.CPUTemplate)
}

func TestVsockFSConfigPersistence(t *testing.T) {
	id := "vsockfs-" + t.Name()
	sandbox := Sandbox{config: &SandboxConfig{
		KubeletRootDir: "/custom/kubelet",
		HypervisorConfig: HypervisorConfig{
			VsockFSDaemon: "/opt/kata/diod",
		},
	}}
	var state persistapi.SandboxState
	sandbox.dumpConfig(&state)
	state.SandboxContainer = id
	store, err := persist.GetDriver()
	if err != nil {
		t.Fatal(err)
	}
	defer store.Destroy(id)
	if err := store.ToDisk(state, nil); err != nil {
		t.Fatal(err)
	}
	loaded, err := loadSandboxConfig(id)
	if err != nil {
		t.Fatal(err)
	}
	assert.Equal(t, "/opt/kata/diod", loaded.HypervisorConfig.VsockFSDaemon)
	assert.Equal(t, "/custom/kubelet", loaded.KubeletRootDir)
}

func TestFirecrackerMemoryHotplugConfigPersistence(t *testing.T) {
	id := t.Name()
	sandbox := Sandbox{config: &SandboxConfig{
		HypervisorType: FirecrackerHypervisor,
		HypervisorConfig: HypervisorConfig{
			VirtioMem:            true,
			MemorySize:           512,
			DefaultMaxMemorySize: 16384,
		},
	}}
	var state persistapi.SandboxState
	sandbox.dumpConfig(&state)
	state.SandboxContainer = id
	store, err := persist.GetDriver()
	if err != nil {
		t.Fatal(err)
	}
	defer store.Destroy(id)
	if err := store.ToDisk(state, nil); err != nil {
		t.Fatal(err)
	}
	loaded, err := loadSandboxConfig(id)
	if err != nil {
		t.Fatal(err)
	}
	assert.True(t, loaded.HypervisorConfig.VirtioMem)
	assert.EqualValues(t, 512, loaded.HypervisorConfig.MemorySize)
	assert.EqualValues(t, 16384, loaded.HypervisorConfig.DefaultMaxMemorySize)
}

func TestSandboxRestore(t *testing.T) {
	var err error
	assert := assert.New(t)
	sconfig := SandboxConfig{
		ID: "test-exp",
		HypervisorConfig: HypervisorConfig{
			DisableNestedVirtualization: true,
			BlockDeviceReadOnlySlots:    1,
		},
	}
	container := make(map[string]*Container)
	container["test-exp"] = &Container{}

	network, err := NewNetwork()
	assert.NoError(err)

	sandbox := Sandbox{
		id:         "test-exp",
		containers: container,
		devManager: manager.NewDeviceManager(config.VirtioSCSI, false, "", 0, nil),
		hypervisor: &mockHypervisor{},
		network:    network,
		ctx:        context.Background(),
		config:     &sconfig,
		state:      types.SandboxState{BlockIndexMap: make(map[int]struct{})},
	}

	sandbox.store, err = persist.GetDriver()
	assert.NoError(err)
	assert.NotNil(sandbox.store)

	// if we don't call Save(), we can get nothing from disk
	err = sandbox.Restore()
	assert.NotNil(t, err)
	assert.True(os.IsNotExist(err))

	// disk data are empty
	err = sandbox.Save()
	assert.NoError(err)

	restoredConfig, err := loadSandboxConfig(sandbox.id)
	if assert.NoError(err) {
		assert.True(restoredConfig.HypervisorConfig.DisableNestedVirtualization)
	}

	err = sandbox.Restore()
	assert.NoError(err)
	assert.Equal(sandbox.state.State, types.StateString(""))
	assert.Equal(sandbox.state.GuestMemoryBlockSizeMB, uint32(0))
	assert.Equal(len(sandbox.state.BlockIndexMap), 0)

	// set state data and Save again
	sandbox.state.State = types.StateString("running")
	sandbox.state.GuestMemoryBlockSizeMB = uint32(1024)
	sandbox.state.BlockIndexMap[2] = struct{}{}
	// flush data to disk
	err = sandbox.Save()
	assert.Nil(err)

	savedConfig, loadErr := loadSandboxConfig(sandbox.id)
	assert.NoError(loadErr)
	assert.Equal(uint32(1), savedConfig.HypervisorConfig.BlockDeviceReadOnlySlots)

	// empty the sandbox
	sandbox.state = types.SandboxState{}
	if sandbox.store, err = persist.GetDriver(); err != nil || sandbox.store == nil {
		t.Fatal("failed to get persist driver")
	}

	// restore data from disk
	err = sandbox.Restore()
	assert.NoError(err)
	assert.Equal(sandbox.state.State, types.StateString("running"))
	assert.Equal(sandbox.state.GuestMemoryBlockSizeMB, uint32(1024))
	assert.Equal(len(sandbox.state.BlockIndexMap), 1)
	assert.Equal(sandbox.state.BlockIndexMap[2], struct{}{})
}
