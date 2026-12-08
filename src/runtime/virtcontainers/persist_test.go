// Copyright (c) 2019 Huawei Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

package virtcontainers

import (
	"context"
	"fmt"
	"os"
	"sync"
	"testing"

	"github.com/kata-containers/kata-containers/src/runtime/pkg/device/config"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/device/manager"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/persist"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
	"github.com/stretchr/testify/assert"
)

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

func TestSandboxSaveConcurrentContainerMutation(t *testing.T) {
	sconfig := SandboxConfig{
		ID: "test-concurrent-save",
		HypervisorConfig: HypervisorConfig{
			DisableNestedVirtualization: true,
			BlockDeviceReadOnlySlots:    1,
		},
	}

	network, err := NewNetwork()
	assert.NoError(t, err)

	sandbox := Sandbox{
		id: "test-concurrent-save",
		containers: map[string]*Container{
			"init": {id: "init"},
		},
		devManager: manager.NewDeviceManager(config.VirtioSCSI, false, "", 0, nil),
		hypervisor: &mockHypervisor{},
		network:    network,
		ctx:        context.Background(),
		config:     &sconfig,
		state:      types.SandboxState{BlockIndexMap: make(map[int]struct{})},
	}

	sandbox.store, err = persist.GetDriver()
	assert.NoError(t, err)

	var wg sync.WaitGroup
	wg.Add(3)

	// Goroutine 1: Sandbox.Save() -> dumpState/dumpMounts iterates s.containers
	// (same call path as wait() -> StopContainer -> Container.stop -> Save).
	go func() {
		defer wg.Done()
		for range 50 {
			_ = sandbox.Save()
		}
	}()

	// Goroutine 2: concurrent addContainer / removeContainer mutates s.containers
	// (same map writes as CreateContainer / DeleteContainer).
	go func() {
		defer wg.Done()
		for i := range 50 {
			id := fmt.Sprintf("c-%d", i)
			_ = sandbox.addContainer(&Container{id: id})
			_ = sandbox.removeContainer(id)
		}
	}()

	// Goroutine 3: lock-free readers (same paths as WaitProcess -> findContainer
	// and shim_metrics -> GetAllContainers).
	go func() {
		defer wg.Done()
		for range 50 {
			_ = sandbox.GetAllContainers()
			_, _ = sandbox.findContainer("init")
		}
	}()

	wg.Wait()
}
