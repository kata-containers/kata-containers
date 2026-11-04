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
	"path"
	"path/filepath"
	"testing"

	taskAPI "github.com/containerd/containerd/api/runtime/task/v2"
	crioption "github.com/containerd/containerd/api/types/runtimeoptions/v1"
	"github.com/containerd/containerd/v2/pkg/namespaces"
	"github.com/containerd/typeurl/v2"
	specs "github.com/opencontainers/runtime-spec/specs-go"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"

	"github.com/kata-containers/kata-containers/src/runtime/pkg/device/config"
	ktu "github.com/kata-containers/kata-containers/src/runtime/pkg/katatestutils"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/katautils"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/oci"
	vc "github.com/kata-containers/kata-containers/src/runtime/virtcontainers"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/compatoci"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/rootless"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/vcmock"
)

func TestCreateSandboxSuccess(t *testing.T) {
	if tc.NotValid(ktu.NeedRoot()) {
		t.Skip(ktu.TestDisabledNeedRoot)
	}

	assert := assert.New(t)

	sandbox := &vcmock.Sandbox{
		MockID: testSandboxID,
		MockContainers: []*vcmock.Container{
			{MockID: testContainerID},
		},
	}

	testingImpl.CreateSandboxFunc = func(ctx context.Context, sandboxConfig vc.SandboxConfig, hookFunc func(context.Context) error) (vc.VCSandbox, error) {
		return sandbox, nil
	}

	defer func() {
		testingImpl.CreateSandboxFunc = nil
	}()

	tmpdir, bundlePath, ociConfigFile := ktu.SetupOCIConfigFile(t)

	runtimeConfig, err := newTestRuntimeConfig(tmpdir, true)
	assert.NoError(err)

	spec, err := compatoci.ParseConfigJSON(bundlePath)
	assert.NoError(err)

	// Force sandbox-type container
	spec.Annotations = make(map[string]string)
	spec.Annotations[testContainerTypeAnnotation] = testContainerTypeSandbox

	// Set a limit to ensure processCgroupsPath() considers the
	// cgroup part of the spec
	limit := int64(1024 * 1024)
	spec.Linux.Resources.Memory = &specs.LinuxMemory{
		Limit: &limit,
	}

	// Rewrite the file
	err = ktu.WriteOCIConfigFile(spec, ociConfigFile)
	assert.NoError(err)

	s := &service{
		id:         testSandboxID,
		containers: make(map[string]*container),
		config:     &runtimeConfig,
		ctx:        context.Background(),
	}

	req := &taskAPI.CreateTaskRequest{
		ID:       testSandboxID,
		Bundle:   bundlePath,
		Terminal: true,
	}

	ctx := namespaces.WithNamespace(context.Background(), "UnitTest")
	_, err = s.Create(ctx, req)
	assert.NoError(err)
}

func TestCreateSandboxFail(t *testing.T) {
	if tc.NotValid(ktu.NeedRoot()) {
		t.Skip(ktu.TestDisabledNeedRoot)
	}

	assert := assert.New(t)

	tmpdir, bundlePath, ociConfigFile := ktu.SetupOCIConfigFile(t)

	runtimeConfig, err := newTestRuntimeConfig(tmpdir, true)
	assert.NoError(err)

	spec, err := compatoci.ParseConfigJSON(bundlePath)
	assert.NoError(err)

	err = ktu.WriteOCIConfigFile(spec, ociConfigFile)
	assert.NoError(err)

	s := &service{
		id:         testSandboxID,
		containers: make(map[string]*container),
		config:     &runtimeConfig,
		ctx:        context.Background(),
	}

	req := &taskAPI.CreateTaskRequest{
		ID:       testSandboxID,
		Bundle:   bundlePath,
		Terminal: true,
	}

	ctx := namespaces.WithNamespace(context.Background(), "UnitTest")
	_, err = s.Create(ctx, req)
	assert.Error(err)
	assert.True(vcmock.IsMockError(err))
}

// TestCreateSandboxFailRollsBackRootlessSetup verifies that rootless resources
// remain provisional until sandbox construction succeeds.
func TestCreateSandboxFailRollsBackRootlessSetup(t *testing.T) {
	assert := assert.New(t)
	expectedErr := fmt.Errorf("sandbox construction failed")

	// Use vcmock's existing injection point to fail after rootless setup and
	// before a sandbox is returned.
	testingImpl.CreateSandboxFunc = func(ctx context.Context, sandboxConfig vc.SandboxConfig, hookFunc func(context.Context) error) (vc.VCSandbox, error) {
		return nil, expectedErr
	}
	defer func() {
		testingImpl.CreateSandboxFunc = nil
	}()

	rolledBack := false
	originalConfigureNonRootHypervisor := configureNonRootHypervisorFunc
	// Replace privileged user and directory setup with a rollback marker. This
	// tests create()'s ownership handoff without modifying users or /run/user.
	configureNonRootHypervisorFunc = func(runtimeConfig *oci.RuntimeConfig, sandboxID string) (func(), error) {
		return func() {
			rolledBack = true
		}, nil
	}
	defer func() {
		configureNonRootHypervisorFunc = originalConfigureNonRootHypervisor
		rootless.SetRootless(false)
	}()

	tmpdir, bundlePath, ociConfigFile := ktu.SetupOCIConfigFile(t)

	runtimeConfig, err := newTestRuntimeConfig(tmpdir, true)
	assert.NoError(err)
	runtimeConfig.HypervisorConfig.Rootless = true
	runtimeConfig.DisableNewNetNs = true

	spec, err := compatoci.ParseConfigJSON(bundlePath)
	assert.NoError(err)

	err = ktu.WriteOCIConfigFile(spec, ociConfigFile)
	assert.NoError(err)

	s := &service{
		id:         testSandboxID,
		containers: make(map[string]*container),
		config:     &runtimeConfig,
		ctx:        context.Background(),
	}

	req := &taskAPI.CreateTaskRequest{
		ID:       testSandboxID,
		Bundle:   bundlePath,
		Terminal: true,
	}

	ctx := namespaces.WithNamespace(context.Background(), "UnitTest")
	_, err = s.Create(ctx, req)
	assert.ErrorIs(err, expectedErr)
	assert.True(rolledBack)
}

func TestCreateSandboxConfigFail(t *testing.T) {
	if tc.NotValid(ktu.NeedRoot()) {
		t.Skip(ktu.TestDisabledNeedRoot)
	}

	assert := assert.New(t)

	tmpdir, bundlePath, _ := ktu.SetupOCIConfigFile(t)

	runtimeConfig, err := newTestRuntimeConfig(tmpdir, true)
	assert.NoError(err)

	spec, err := compatoci.ParseConfigJSON(bundlePath)
	assert.NoError(err)

	quota := int64(0)
	limit := int64(0)

	spec.Linux.Resources.Memory = &specs.LinuxMemory{
		Limit: &limit,
	}

	// specify an invalid spec
	spec.Linux.Resources.CPU = &specs.LinuxCPU{
		Quota: &quota,
	}

	s := &service{
		id:         testSandboxID,
		containers: make(map[string]*container),
		config:     &runtimeConfig,
		ctx:        context.Background(),
	}

	req := &taskAPI.CreateTaskRequest{
		ID:       testSandboxID,
		Bundle:   bundlePath,
		Terminal: true,
	}

	ctx := namespaces.WithNamespace(context.Background(), "UnitTest")
	_, err = s.Create(ctx, req)
	assert.Error(err)
	assert.True(vcmock.IsMockError(err))
}

func TestValidateRestoreRequest(t *testing.T) {
	tests := []struct {
		name          string
		containerType vc.ContainerType
		checkpoint    string
		restoreMarked bool
		wantErr       string
	}{
		{name: "ordinary pod sandbox", containerType: vc.PodSandbox},
		{name: "ordinary pod container", containerType: vc.PodContainer},
		{name: "ordinary single container", containerType: vc.SingleContainer},
		{name: "phase one pod sandbox restore", containerType: vc.PodSandbox, checkpoint: "/checkpoint"},
		{name: "phase two pod container adoption", containerType: vc.PodContainer, checkpoint: "/checkpoint", restoreMarked: true},
		{name: "legacy single container restore", containerType: vc.SingleContainer, checkpoint: "/checkpoint", restoreMarked: true},
		{name: "marker without checkpoint", containerType: vc.PodContainer, restoreMarked: true, wantErr: "requires a checkpoint path"},
		{name: "pod container checkpoint without marker", containerType: vc.PodContainer, checkpoint: "/checkpoint", wantErr: "phase-two restore requires"},
		{name: "pod sandbox checkpoint with marker", containerType: vc.PodSandbox, checkpoint: "/checkpoint", restoreMarked: true, wantErr: "must not set"},
		{name: "single container checkpoint without marker", containerType: vc.SingleContainer, checkpoint: "/checkpoint", wantErr: "requires"},
		{name: "unsupported restore container type", containerType: vc.UnknownContainerType, checkpoint: "/checkpoint", wantErr: "unsupported"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			err := validateRestoreRequest(tt.containerType, tt.checkpoint, tt.restoreMarked)
			if tt.wantErr == "" {
				assert.NoError(t, err)
				return
			}
			assert.ErrorContains(t, err, tt.wantErr)
		})
	}
}

func TestCreatePodSandboxPhaseOneRestore(t *testing.T) {
	assert := assert.New(t)

	checkpointDir := t.TempDir()
	guestContainerID := "restored-guest-container"
	configData := []byte(`{"id":"` + guestContainerID + `","source":{"sandbox_id":"old-sandbox","infra":{"guest_id":"old-infra","init_exec_token":"infra-init"},"workload":{"guest_id":"` + guestContainerID + `","init_exec_token":"workload-init"}}}`)
	assert.NoError(os.WriteFile(filepath.Join(checkpointDir, checkpointConfigDumpFile), configData, 0o600))

	sandbox := &vcmock.Sandbox{
		MockID:         testSandboxID,
		MockContainers: []*vcmock.Container{{MockID: testSandboxID}},
	}
	previousCreate := testingImpl.CreateSandboxFunc
	var gotRestoreConfig *vc.VMRestoreConfig
	testingImpl.CreateSandboxFunc = func(ctx context.Context, sandboxConfig vc.SandboxConfig, hookFunc func(context.Context) error) (vc.VCSandbox, error) {
		gotRestoreConfig = sandboxConfig.RestoreConfig
		return sandbox, nil
	}
	defer func() {
		testingImpl.CreateSandboxFunc = previousCreate
	}()

	originalStartManagementServer := defaultStartManagementServerFunc
	defaultStartManagementServerFunc = nil
	defer func() {
		defaultStartManagementServerFunc = originalStartManagementServer
	}()

	tmpdir, bundlePath, ociConfigFile := ktu.SetupOCIConfigFile(t)
	runtimeConfig, err := newTestRuntimeConfig(tmpdir, true)
	assert.NoError(err)
	runtimeConfig.DisableNewNetNs = true

	spec, err := compatoci.ParseConfigJSON(bundlePath)
	assert.NoError(err)
	spec.Annotations = map[string]string{testContainerTypeAnnotation: testContainerTypeSandbox}
	assert.NoError(ktu.WriteOCIConfigFile(spec, ociConfigFile))

	s := &service{
		id:         testSandboxID,
		containers: make(map[string]*container),
		config:     &runtimeConfig,
		ctx:        context.Background(),
	}
	req := &taskAPI.CreateTaskRequest{
		ID:         testSandboxID,
		Bundle:     bundlePath,
		Terminal:   true,
		Checkpoint: checkpointDir,
	}

	shimContainer, err := create(context.Background(), s, req)
	require.NoError(t, err)
	require.NotNil(t, shimContainer)
	assert.True(shimContainer.restored)
	require.NotNil(t, gotRestoreConfig)
	assert.Equal(checkpointDir, gotRestoreConfig.SourcePath)
	assert.Equal(guestContainerID, gotRestoreConfig.PendingWorkloadGuestID)
	assert.True(gotRestoreConfig.DeferWorkloadAdoption)
	require.NotNil(t, gotRestoreConfig.Source)
	assert.Equal("old-infra", gotRestoreConfig.Source.Infra.GuestID)
	assert.Equal("infra-init", shimContainer.initProcessID())
}

func TestParseRestoreMetadata(t *testing.T) {
	assert := assert.New(t)

	metadata, err := parseRestoreMetadata(&taskAPI.CreateTaskRequest{})
	assert.NoError(err)
	assert.Nil(metadata)

	checkpointDir := t.TempDir()
	checkpointID := "checkpoint-container-id"
	configData := []byte(`{"id":"` + checkpointID + `"}`)
	assert.NoError(os.WriteFile(filepath.Join(checkpointDir, checkpointConfigDumpFile), configData, 0o600))

	metadata, err = parseRestoreMetadata(&taskAPI.CreateTaskRequest{Checkpoint: " " + checkpointDir + " "})
	assert.NoError(err)
	assert.NotNil(metadata)
	assert.Equal(checkpointDir, metadata.checkpointPath)
	assert.Equal(checkpointID, metadata.guestContainerID)
}

func TestParseRestoreMetadataRejectsMissingGuestContainerIdentity(t *testing.T) {
	checkpointDir := t.TempDir()
	assert.NoError(t, os.WriteFile(filepath.Join(checkpointDir, checkpointConfigDumpFile), []byte(`{}`), 0o600))

	_, err := parseRestoreMetadata(&taskAPI.CreateTaskRequest{Checkpoint: checkpointDir})

	assert.ErrorContains(t, err, "has no container ID")
}

func TestCreateRejectsUnmarkedRestoreForPodContainer(t *testing.T) {
	assert := assert.New(t)

	tmpdir, bundlePath, ociConfigFile := ktu.SetupOCIConfigFile(t)
	runtimeConfig, err := newTestRuntimeConfig(tmpdir, true)
	assert.NoError(err)

	spec, err := compatoci.ParseConfigJSON(bundlePath)
	assert.NoError(err)
	spec.Annotations = make(map[string]string)
	spec.Annotations[testContainerTypeAnnotation] = testContainerTypeContainer
	spec.Annotations[testSandboxIDAnnotation] = testSandboxID
	err = ktu.WriteOCIConfigFile(spec, ociConfigFile)
	assert.NoError(err)

	s := &service{
		id:         testContainerID,
		containers: make(map[string]*container),
		config:     &runtimeConfig,
		ctx:        context.Background(),
	}

	req := &taskAPI.CreateTaskRequest{
		ID:         testContainerID,
		Bundle:     bundlePath,
		Terminal:   true,
		Checkpoint: "/tmp/checkpoint",
	}

	ctx := namespaces.WithNamespace(context.Background(), "UnitTest")
	_, err = s.Create(ctx, req)
	assert.Error(err)
	assert.Contains(err.Error(), "phase-two restore requires")
}

func TestCreateContainerSuccess(t *testing.T) {
	assert := assert.New(t)

	sandbox := &vcmock.Sandbox{
		MockID: testSandboxID,
		CreateContainerFunc: func(containerConfig vc.ContainerConfig) (vc.VCContainer, error) {
			return &vcmock.Container{}, nil
		},
	}

	tmpdir, bundlePath, ociConfigFile := ktu.SetupOCIConfigFile(t)

	runtimeConfig, err := newTestRuntimeConfig(tmpdir, true)
	assert.NoError(err)

	spec, err := compatoci.ParseConfigJSON(bundlePath)
	assert.NoError(err)

	// set expected container type and sandboxID
	spec.Annotations = make(map[string]string)
	spec.Annotations[testContainerTypeAnnotation] = testContainerTypeContainer
	spec.Annotations[testSandboxIDAnnotation] = testSandboxID

	// rewrite file
	err = ktu.WriteOCIConfigFile(spec, ociConfigFile)
	assert.NoError(err)

	s := &service{
		id:         testContainerID,
		sandbox:    sandbox,
		containers: make(map[string]*container),
		config:     &runtimeConfig,
		ctx:        context.Background(),
	}

	req := &taskAPI.CreateTaskRequest{
		ID:       testContainerID,
		Bundle:   bundlePath,
		Terminal: true,
	}

	ctx := namespaces.WithNamespace(context.Background(), "UnitTest")
	_, err = s.Create(ctx, req)
	assert.NoError(err)
}

func TestCreateContainerFail(t *testing.T) {
	assert := assert.New(t)

	tmpdir, bundlePath, ociConfigFile := ktu.SetupOCIConfigFile(t)

	runtimeConfig, err := newTestRuntimeConfig(tmpdir, true)
	assert.NoError(err)

	spec, err := compatoci.ParseConfigJSON(bundlePath)
	assert.NoError(err)

	spec.Annotations = make(map[string]string)
	spec.Annotations[testContainerTypeAnnotation] = testContainerTypeContainer
	spec.Annotations[testSandboxIDAnnotation] = testSandboxID

	err = ktu.WriteOCIConfigFile(spec, ociConfigFile)
	assert.NoError(err)

	// doesn't create sandbox first
	s := &service{
		id:         testContainerID,
		containers: make(map[string]*container),
		config:     &runtimeConfig,
		ctx:        context.Background(),
	}

	req := &taskAPI.CreateTaskRequest{
		ID:       testContainerID,
		Bundle:   bundlePath,
		Terminal: true,
	}

	ctx := namespaces.WithNamespace(context.Background(), "UnitTest")
	_, err = s.Create(ctx, req)
	assert.Error(err)
	assert.False(vcmock.IsMockError(err))
}

func TestCreateContainerConfigFail(t *testing.T) {
	assert := assert.New(t)

	sandbox := &vcmock.Sandbox{
		MockID: testSandboxID,
	}

	sandbox.CreateContainerFunc = func(conf vc.ContainerConfig) (vc.VCContainer, error) {
		return &vcmock.Container{}, nil
	}

	defer func() {
		sandbox.CreateContainerFunc = nil
	}()

	tmpdir, bundlePath, ociConfigFile := ktu.SetupOCIConfigFile(t)

	runtimeConfig, err := newTestRuntimeConfig(tmpdir, true)
	assert.NoError(err)

	spec, err := compatoci.ParseConfigJSON(bundlePath)
	assert.NoError(err)

	// set the error containerType
	spec.Annotations = make(map[string]string)
	spec.Annotations[testContainerTypeAnnotation] = "errorType"
	spec.Annotations[testSandboxIDAnnotation] = testSandboxID

	err = ktu.WriteOCIConfigFile(spec, ociConfigFile)
	assert.NoError(err)

	s := &service{
		id:         testContainerID,
		sandbox:    sandbox,
		containers: make(map[string]*container),
		config:     &runtimeConfig,
		ctx:        context.Background(),
	}

	req := &taskAPI.CreateTaskRequest{
		ID:       testContainerID,
		Bundle:   bundlePath,
		Terminal: true,
	}

	ctx := namespaces.WithNamespace(context.Background(), "UnitTest")
	_, err = s.Create(ctx, req)
	assert.Error(err)
}

func createAllRuntimeConfigFiles(dir, hypervisor string) (runtimeConfig string, err error) {
	var hotPlugVFIO config.PCIePort
	var coldPlugVFIO config.PCIePort
	if dir == "" {
		return "", fmt.Errorf("BUG: need directory")
	}

	if hypervisor == "" {
		return "", fmt.Errorf("BUG: need hypervisor")
	}

	hypervisorPath := path.Join(dir, "hypervisor")
	kernelPath := path.Join(dir, "kernel")
	kernelParams := "foo=bar xyz"
	imagePath := path.Join(dir, "image")
	rootfsType := "ext4"
	logDir := path.Join(dir, "logs")
	logPath := path.Join(logDir, "runtime.log")
	machineType := "machineType"
	disableBlockDevice := true
	blockDeviceDriver := "virtio-scsi"
	enableIOThreads := true
	disableNewNetNs := false
	sharedFS := "virtio-9p"
	virtioFSdaemon := path.Join(dir, "virtiofsd")
	hotPlugVFIO = config.BridgePort
	coldPlugVFIO = config.NoPort
	pcieRootPort := uint32(0)
	pcieSwitchPort := uint32(0)

	configFileOptions := ktu.RuntimeConfigOptions{
		Hypervisor:        "qemu",
		HypervisorPath:    hypervisorPath,
		KernelPath:        kernelPath,
		ImagePath:         imagePath,
		RootfsType:        rootfsType,
		KernelParams:      kernelParams,
		MachineType:       machineType,
		LogPath:           logPath,
		DisableBlock:      disableBlockDevice,
		BlockDeviceDriver: blockDeviceDriver,
		EnableIOThreads:   enableIOThreads,
		DisableNewNetNs:   disableNewNetNs,
		SharedFS:          sharedFS,
		VirtioFSDaemon:    virtioFSdaemon,
		HotPlugVFIO:       hotPlugVFIO,
		ColdPlugVFIO:      coldPlugVFIO,
		PCIeRootPort:      pcieRootPort,
		PCIeSwitchPort:    pcieSwitchPort,
	}

	runtimeConfigFileData := ktu.MakeRuntimeConfigFileData(configFileOptions)

	configPath := path.Join(dir, "runtime.toml")
	err = os.WriteFile(configPath, []byte(runtimeConfigFileData), os.FileMode(0640))
	if err != nil {
		return "", err
	}

	files := []string{hypervisorPath, kernelPath, imagePath}

	for _, file := range files {
		// create the resource (which must be >0 bytes)
		err := os.WriteFile(file, []byte("foo"), os.FileMode(0640))
		if err != nil {
			return "", err
		}
	}

	return configPath, nil
}

func TestCreateLoadRuntimeConfig(t *testing.T) {
	assert := assert.New(t)

	tmpdir := t.TempDir()

	config, err := createAllRuntimeConfigFiles(tmpdir, "qemu")
	assert.NoError(err)

	s := &service{
		id:  testSandboxID,
		ctx: context.Background(),
	}
	r := &taskAPI.CreateTaskRequest{}

	// set all to fake path
	fakeConfig := "foobar"
	option := &crioption.Options{ConfigPath: fakeConfig}
	r.Options, err = typeurl.MarshalAnyToProto(option)
	assert.NoError(err)
	err = os.Setenv("KATA_CONF_FILE", fakeConfig)
	assert.NoError(err)
	defer os.Setenv("KATA_CONF_FILE", "")

	// fake config should fail
	_, err = loadRuntimeConfig(s, r)
	assert.Error(err)

	// existing but non-shipped config should be rejected
	maliciousConfig := path.Join(tmpdir, "malicious.toml")
	err = os.WriteFile(maliciousConfig, []byte("[hypervisor.qemu]\n"), os.FileMode(0640))
	assert.NoError(err)
	err = os.Setenv("KATA_CONF_FILE", maliciousConfig)
	assert.NoError(err)
	option.ConfigPath = ""
	r.Options, err = typeurl.MarshalAnyToProto(option)
	assert.NoError(err)
	_, err = loadRuntimeConfig(s, r)
	assert.Error(err)

	// 1. shimv2 create task option
	option.ConfigPath = config
	r.Options, err = typeurl.MarshalAnyToProto(option)
	assert.NoError(err)
	_, err = loadRuntimeConfig(s, r)
	assert.NoError(err)
	option.ConfigPath = ""
	r.Options, err = typeurl.MarshalAnyToProto(option)
	assert.NoError(err)

	// 2. environment
	err = os.Setenv("KATA_CONF_FILE", config)
	assert.NoError(err)
	_, err = loadRuntimeConfig(s, r)
	assert.NoError(err)
}

func TestIsShippedKataConfigPath(t *testing.T) {
	tmpdir := t.TempDir()

	// Setup: Create test config files
	shippedConfigPath := path.Join(tmpdir, "shipped.toml")
	maliciousConfigPath := path.Join(tmpdir, "malicious.toml")
	nonExistentPath := path.Join(tmpdir, "nonexistent.toml")

	require.NoError(t, os.WriteFile(shippedConfigPath, []byte("[hypervisor.qemu]\n"), 0640))
	require.NoError(t, os.WriteFile(maliciousConfigPath, []byte("[hypervisor.qemu]\n"), 0640))

	// Configure shipped path
	defaultConfigPaths := katautils.GetDefaultConfigFilePaths()
	defer katautils.SetConfigOptions("", defaultConfigPaths[1], defaultConfigPaths[0])
	katautils.SetConfigOptions("", shippedConfigPath, "")

	tests := []struct {
		name     string
		path     string
		expected bool
		reason   string
	}{
		{
			name:     "shipped config is accepted",
			path:     shippedConfigPath,
			expected: true,
			reason:   "path matches configured default",
		},
		{
			name:     "malicious config is rejected",
			path:     maliciousConfigPath,
			expected: false,
			reason:   "path does not match any default",
		},
		{
			name:     "non-existent path is rejected",
			path:     nonExistentPath,
			expected: false,
			reason:   "path cannot be resolved",
		},
		{
			name:     "empty path is rejected",
			path:     "",
			expected: false,
			reason:   "empty path is invalid",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			result := isShippedKataConfigPath(tt.path)
			assert.Equal(t, tt.expected, result,
				"isShippedKataConfigPath(%q) = %v, want %v: %s",
				tt.path, result, tt.expected, tt.reason)
		})
	}
}
