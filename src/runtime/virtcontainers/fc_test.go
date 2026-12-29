//go:build linux

// Copyright (c) 2019 Intel Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

package virtcontainers

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/firecracker/client/models"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
	"github.com/stretchr/testify/assert"
)

func TestFCSetVMBaseConfigCPUTemplate(t *testing.T) {
	tests := []struct {
		name        string
		cpuTemplate string
		expected    *models.CPUTemplate
		wantErr     bool
	}{
		{name: "empty"},
		{name: "T2", cpuTemplate: "T2", expected: models.CPUTemplateT2.Pointer()},
		{name: "invalid", cpuTemplate: "invalid", wantErr: true},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			fc := firecracker{fcConfig: &types.FcConfig{}}
			err := fc.fcSetVMBaseConfig(context.Background(), 128, 2, false, test.cpuTemplate)
			if test.wantErr {
				assert.Error(t, err)
				assert.Nil(t, fc.fcConfig.MachineConfig)
				return
			}

			assert.NoError(t, err)
			assert.Equal(t, test.expected, fc.fcConfig.MachineConfig.CPUTemplate)
		})
	}
}

func TestFCGenerateSocket(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}
	i, err := fc.GenerateSocket("a")
	assert.NoError(err)
	assert.NotNil(i)

	hvsock, ok := i.(types.HybridVSock)
	assert.True(ok)
	assert.NotEmpty(hvsock.UdsPath)

	// Path must be absolute
	assert.True(strings.HasPrefix(hvsock.UdsPath, "/"))

	assert.NotZero(hvsock.Port)
}

func TestFCTruncateID(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}

	testLongID := "3ef98eb7c6416be11e0accfed2f4e6560e07f8e33fa8d31922fd4d61747d7ead"
	expectedID := "3ef98eb7c6416be11e0accfed2f4e656"
	id := fc.truncateID(testLongID)
	assert.Equal(expectedID, id)

	testShortID := "3ef98eb7c6416be11"
	expectedID = "3ef98eb7c6416be11"
	id = fc.truncateID(testShortID)
	assert.Equal(expectedID, id)
}

func TestFCParseVersion(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}

	// correct versions
	for rawVersion, v := range map[string]string{"Firecracker v0.23.1": "0.23.1", "Firecracker v0.25.0\nSupported snapshot data format versions: 0.23.0": "0.25.0"} {
		parsedVersion, err := fc.parseVersion(rawVersion)
		assert.NoError(err)
		assert.Equal(parsedVersion, v)
	}

	// wrong version str
	rawVersion := "Firecracker_v0.23.0"
	parsedVersion, err := fc.parseVersion(rawVersion)
	assert.Error(err)
	assert.Equal(parsedVersion, "")
}

func TestFCCheckVersion(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}

	// correct version
	v := "0.23.0"
	err := fc.checkVersion(v)
	assert.NoError(err)

	// version too low
	v = "0.1.1"
	err = fc.checkVersion(v)
	assert.Error(err)
	b := err.Error()
	assert.True(strings.Contains(b, "version 0.1.1 is not supported")) // sanity

	// version is malformed
	v = "Firecracker v0.23.0"
	err = fc.checkVersion(v)
	assert.Error(err)
	b = err.Error()
	assert.True(strings.Contains(b, "Malformed firecracker version:")) // sanity
}

func TestFCGetVersionNumber(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}
	_, err := fc.getVersionNumber()
	assert.Error(err)
}

func TestFCDriveIndexToID(t *testing.T) {
	assert := assert.New(t)

	d := fcDriveIndexToID(5)
	assert.Equal(d, "drive_5")
}

func TestFCPauseVM(t *testing.T) {
	assert := assert.New(t)

	// No VMM socket: the API call must fail instead of silently succeeding.
	fc := firecracker{}
	ctx := context.Background()
	err := fc.PauseVM(ctx)
	assert.Error(err)
}

func TestFCSaveVMMissingPaths(t *testing.T) {
	assert := assert.New(t)

	// Without MemoryPath/DevicesStatePath SaveVM must refuse to run rather
	// than pretend the VM was saved.
	fc := firecracker{}
	err := fc.SaveVM()
	assert.Error(err)
	assert.Contains(err.Error(), "Missing MemoryPath/DevicesStatePath")
}

func TestFCSnapshotPaths(t *testing.T) {
	assert := assert.New(t)

	tmpDir := t.TempDir()

	fc := firecracker{}
	fc.id = "snaptest"
	fc.config.MemoryPath = filepath.Join(tmpDir, "memory")
	fc.config.DevicesStatePath = filepath.Join(tmpDir, "state")

	// Non-jailed: jailed paths equal the host paths.
	memHost, memJailed, stateHost, stateJailed, err := fc.fcSnapshotPaths()
	assert.NoError(err)
	assert.Equal(memHost, filepath.Join(tmpDir, "memory"))
	assert.Equal(memJailed, memHost)
	assert.Equal(stateHost, filepath.Join(tmpDir, "state"))
	assert.Equal(stateJailed, stateHost)

	// Jailed: host paths are rebased onto the jailer root, API paths onto /.
	fc.jailed = true
	fc.jailerRoot = filepath.Join(tmpDir, "root")
	memHost, memJailed, stateHost, stateJailed, err = fc.fcSnapshotPaths()
	assert.NoError(err)
	assert.Equal(memHost, filepath.Join(fc.jailerRoot, "memory"))
	assert.Equal(memJailed, "/memory")
	assert.Equal(stateHost, filepath.Join(fc.jailerRoot, "state"))
	assert.Equal(stateJailed, "/state")
}

func TestFCStageRestoreDriveLayout(t *testing.T) {
	assert := assert.New(t)
	jailerRoot := t.TempDir()
	fc := firecracker{jailed: true, jailerRoot: jailerRoot, fcConfig: &types.FcConfig{}}

	assert.NoError(fc.stageRestoreDriveLayout(context.Background()))
	for i := 0; i < FirecrackerDiskPoolSize; i++ {
		path := filepath.Join(jailerRoot, fcDriveIndexToID(i))
		info, err := os.Stat(path)
		assert.NoError(err)
		assert.True(info.Mode().IsRegular())
	}
	assert.Len(fc.fcConfig.Drives, FirecrackerDiskPoolSize)
	assert.Equal("/drive_7", *fc.fcConfig.Drives[FirecrackerDiskPoolSize-1].PathOnHost)
}

func TestFCStageRestoreDriveLayoutForUnjailedTarget(t *testing.T) {
	assert := assert.New(t)
	jailerRoot := t.TempDir()
	fc := firecracker{jailerRoot: jailerRoot, fcConfig: &types.FcConfig{}}

	assert.NoError(fc.stageRestoreDriveLayout(context.Background()))
	for i := 0; i < FirecrackerDiskPoolSize; i++ {
		path := filepath.Join(jailerRoot, fcDriveIndexToID(i))
		info, err := os.Stat(path)
		assert.NoError(err)
		assert.True(info.Mode().IsRegular())
	}
	assert.Len(fc.fcConfig.Drives, FirecrackerDiskPoolSize)
	assert.Equal(filepath.Join(jailerRoot, "drive_7"), *fc.fcConfig.Drives[FirecrackerDiskPoolSize-1].PathOnHost)
}

func TestFCStageRestoreRootfsRejectsMissingImage(t *testing.T) {
	assert := assert.New(t)
	fc := firecracker{
		jailerRoot: t.TempDir(),
		config:     HypervisorConfig{ImagePath: filepath.Join(t.TempDir(), "missing-rootfs")},
	}

	err := fc.stageRestoreRootfs(context.Background())
	assert.Error(err)
	assert.Contains(err.Error(), "stage Firecracker restore rootfs")
}

func TestFCStageRestoreSnapshotIntoJail(t *testing.T) {
	assert := assert.New(t)

	sourceDir := t.TempDir()
	jailerRoot := filepath.Join(t.TempDir(), "root")
	assert.NoError(os.MkdirAll(jailerRoot, 0o750))

	memoryPath := filepath.Join(sourceDir, "memory")
	statePath := filepath.Join(sourceDir, "state")
	assert.NoError(os.WriteFile(memoryPath, []byte("memory snapshot"), 0o600))
	assert.NoError(os.WriteFile(statePath, []byte("state snapshot"), 0o600))

	fc := firecracker{
		jailed:     true,
		jailerRoot: jailerRoot,
		config: HypervisorConfig{
			MemoryPath:       memoryPath,
			DevicesStatePath: statePath,
		},
	}

	assert.NoError(fc.stageRestoreSnapshot())
	memoryContents, err := os.ReadFile(filepath.Join(jailerRoot, "memory"))
	assert.NoError(err)
	assert.Equal([]byte("memory snapshot"), memoryContents)
	stateContents, err := os.ReadFile(filepath.Join(jailerRoot, "state"))
	assert.NoError(err)
	assert.Equal([]byte("state snapshot"), stateContents)
}

func TestFCStageRestoreSnapshotRejectsMissingSource(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{
		jailed:     true,
		jailerRoot: t.TempDir(),
		config: HypervisorConfig{
			MemoryPath:       filepath.Join(t.TempDir(), "memory"),
			DevicesStatePath: filepath.Join(t.TempDir(), "state"),
		},
	}

	err := fc.stageRestoreSnapshot()
	assert.Error(err)
	assert.Contains(err.Error(), "restore snapshot file")
}

func TestFCRestoreVMRejectsBootedTarget(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}
	fc.state.set(vmReady)
	err := fc.RestoreVM(context.Background(), true)
	assert.Error(err)
	assert.Contains(err.Error(), "API-ready and unbooted")
}

func TestFCResumeVM(t *testing.T) {
	assert := assert.New(t)

	// No VMM socket: the API call must fail instead of silently succeeding.
	fc := firecracker{}
	ctx := context.Background()
	err := fc.ResumeVM(ctx)
	assert.Error(err)
}

func TestFCGetVirtioFsPid(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}
	pid := fc.GetVirtioFsPid()
	assert.Nil(pid)
}

func TestFCIsRateLimiterBuiltin(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}
	rl := fc.IsRateLimiterBuiltin()
	assert.True(rl)
}

func TestFCCheck(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}
	err := fc.Check()
	assert.NoError(err)
}

func TestFCGetPids(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}
	pids := fc.GetPids()
	assert.Equal(len(pids), 1)
}

func TestFCCleanup(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}
	ctx := context.Background()
	err := fc.Cleanup(ctx)
	assert.NoError(err)
}

func TestFCToGrpc(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}
	ctx := context.Background()
	_, err := fc.toGrpc(ctx)
	assert.Error(err)
}

func TestFCHypervisorConfig(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}
	config := fc.HypervisorConfig()
	assert.Equal(fc.config, config)
}

func TestFCGetTotalMemoryMB(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}
	ctx := context.Background()

	var initialMemSize uint32 = 1024

	fc.config.MemorySize = 1024
	memSize := fc.GetTotalMemoryMB(ctx)
	assert.Equal(memSize, initialMemSize)
}

func TestFCClient(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}
	ctx := context.Background()

	conn := fc.client(ctx)
	assert.Equal(conn, fc.connection)
}

func TestFCVmRunning(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}
	ctx := context.Background()
	sr := fc.vmRunning(ctx)
	assert.False(sr)
}

func TestFCCreateJailedDrive(t *testing.T) {
	assert := assert.New(t)

	fc := firecracker{}

	driveID := fcDriveIndexToID(0)
	_, err := fc.createJailedDrive(driveID)
	assert.NoError(err)
}

func TestFcSetConfig(t *testing.T) {
	assert := assert.New(t)

	config := HypervisorConfig{
		HypervisorPath: "/some/where/firecracker",
		KernelPath:     "/some/where/kernel",
		ImagePath:      "/some/where/image",
		JailerPath:     "/some/where/jailer",
		Debug:          true,
	}

	fc := firecracker{}

	assert.Equal(fc.config, HypervisorConfig{})

	err := fc.setConfig(&config)
	assert.NoError(err)

	assert.Equal(fc.config, config)
}

func TestReadJailedFirecrackerPID(t *testing.T) {
	assert := assert.New(t)

	tests := []struct {
		name        string
		fileContent string
		createFile  bool
		expectPID   int
		expectError bool
	}{
		{
			name:        "valid pid",
			fileContent: "12345",
			createFile:  true,
			expectPID:   12345,
			expectError: false,
		},
		{
			name:        "valid pid with trailing newline",
			fileContent: "12345\n",
			createFile:  true,
			expectPID:   12345,
			expectError: false,
		},
		{
			name:        "valid pid with surrounding whitespace",
			fileContent: "  12345  \n",
			createFile:  true,
			expectPID:   12345,
			expectError: false,
		},
		{
			name:        "missing file",
			createFile:  false,
			expectError: true,
		},
		{
			name:        "non-numeric content",
			fileContent: "not-a-pid",
			createFile:  true,
			expectError: true,
		},
		{
			name:        "zero pid",
			fileContent: "0",
			createFile:  true,
			expectError: true,
		},
		{
			name:        "negative pid",
			fileContent: "-1",
			createFile:  true,
			expectError: true,
		},
		{
			name:        "empty file",
			fileContent: "",
			createFile:  true,
			expectError: true,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			tmpDir := t.TempDir()
			fc := firecracker{jailerRoot: tmpDir}

			if tt.createFile {
				pidFile := filepath.Join(tmpDir, "firecracker.pid")
				err := os.WriteFile(pidFile, []byte(tt.fileContent), 0644)
				assert.NoError(err)
			}

			pid, err := fc.readJailedFirecrackerPID()
			if tt.expectError {
				assert.Error(err)
				assert.Equal(0, pid)
			} else {
				assert.NoError(err)
				assert.Equal(tt.expectPID, pid)
			}
		})
	}
}
