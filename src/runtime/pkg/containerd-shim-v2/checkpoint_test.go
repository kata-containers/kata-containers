// Copyright (c) 2026 Bocloud
//
// SPDX-License-Identifier: Apache-2.0
//

package containerdshim

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"testing"
	"time"

	taskAPI "github.com/containerd/containerd/api/runtime/task/v2"
	runcoptions "github.com/containerd/containerd/api/types/runc/options"
	"github.com/containerd/containerd/archive"
	"github.com/containerd/typeurl/v2"
	"github.com/kata-containers/kata-containers/src/runtime/pkg/oci"
	vc "github.com/kata-containers/kata-containers/src/runtime/virtcontainers"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/vcmock"
	vctypes "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
	"github.com/opencontainers/runtime-spec/specs-go"
	"github.com/stretchr/testify/assert"
)

func checkpointService(t *testing.T, sandbox *vcmock.Sandbox) (*service, error) {
	t.Helper()
	s := &service{
		id:         testSandboxID,
		sandbox:    sandbox,
		containers: make(map[string]*container),
		config:     &oci.RuntimeConfig{HypervisorType: vc.FirecrackerHypervisor},
	}
	c, err := newContainer(s, &taskAPI.CreateTaskRequest{ID: testContainerID}, "", nil, true)
	if err != nil {
		return nil, err
	}
	c.spec = &spec
	s.containers[testContainerID] = c
	return s, nil
}

var spec = specs.Spec{
	Version: "1.0.2",
	Root:    &specs.Root{Readonly: true},
}

func checkpointRequest(t *testing.T, imageDir, workDir string) *taskAPI.CheckpointTaskRequest {
	t.Helper()

	anyOpts, err := typeurl.MarshalAnyToProto(&runcoptions.CheckpointOptions{ImagePath: imageDir, WorkPath: workDir})
	assert.NoError(t, err)

	return &taskAPI.CheckpointTaskRequest{
		ID:      testContainerID,
		Options: anyOpts,
	}
}

func prepareCheckpointVMSnapshot(t *testing.T, s *service) {
	t.Helper()

	snapshotDir := t.TempDir()
	memoryPath := filepath.Join(snapshotDir, "memory")
	statePath := filepath.Join(snapshotDir, "state")
	assert.NoError(t, os.WriteFile(memoryPath, []byte("memory snapshot"), 0o600))
	assert.NoError(t, os.WriteFile(statePath, []byte("state snapshot"), 0o600))

	s.sandbox.(*vcmock.Sandbox).StatusFunc = func() vc.SandboxStatus {
		return vc.SandboxStatus{
			Hypervisor: vc.FirecrackerHypervisor,
			HypervisorConfig: vc.HypervisorConfig{
				MemoryPath:       memoryPath,
				DevicesStatePath: statePath,
			},
		}
	}
}

func TestCheckpointSavesSandboxVM(t *testing.T) {
	var calls []string
	sandbox := &vcmock.Sandbox{
		MockID: testSandboxID,
		PauseFunc: func() error {
			calls = append(calls, "pause")
			return nil
		},
		SaveFunc: func() error {
			calls = append(calls, "save")
			return nil
		},
		ResumeFunc: func() error {
			calls = append(calls, "resume")
			return nil
		},
		StatusContainerFunc: func(contID string) (vc.ContainerStatus, error) {
			return vc.ContainerStatus{
				ID:        contID,
				StartTime: time.Unix(1700000000, 0),
				State:     vctypes.ContainerState{State: vctypes.StateRunning},
			}, nil
		},
		StatsContainerFunc: func(contID string) (vc.ContainerStats, error) {
			return vc.ContainerStats{
				CgroupStats: &vc.CgroupStats{
					MemoryStats: vc.MemoryStats{
						Usage: vc.MemoryData{Usage: 8192},
					},
				},
			}, nil
		},
	}
	checkpointDir := t.TempDir()
	workDir := t.TempDir()

	s, err := checkpointService(t, sandbox)
	assert.NoError(t, err)
	prepareCheckpointVMSnapshot(t, s)
	s.hpid = 1234

	_, err = s.Checkpoint(context.Background(), checkpointRequest(t, checkpointDir, workDir))
	assert.NoError(t, err)
	assert.Equal(t, []string{"pause", "save", "resume"}, calls)

	assert.FileExists(t, filepath.Join(checkpointDir, checkpointConfigDumpFile))
	restoreMetadata, err := parseRestoreMetadata(&taskAPI.CreateTaskRequest{Checkpoint: checkpointDir})
	assert.NoError(t, err)
	assert.Equal(t, testContainerID, restoreMetadata.guestContainerID)
	assert.FileExists(t, filepath.Join(checkpointDir, checkpointSpecDumpFile))
	assert.FileExists(t, filepath.Join(checkpointDir, checkpointStatusDumpFile))
	assert.FileExists(t, filepath.Join(checkpointDir, checkpointStatusFile))
	assert.NoFileExists(t, filepath.Join(checkpointDir, "rootfs-diff.tar"))
	checkpointMemoryPath := filepath.Join(checkpointDir, "memory")
	checkpointStatePath := filepath.Join(checkpointDir, "state")
	assert.FileExists(t, checkpointMemoryPath)
	assert.FileExists(t, checkpointStatePath)
	checkpointMemory, err := os.ReadFile(checkpointMemoryPath)
	assert.NoError(t, err)
	assert.Equal(t, []byte("memory snapshot"), checkpointMemory)
	checkpointState, err := os.ReadFile(checkpointStatePath)
	assert.NoError(t, err)
	assert.Equal(t, []byte("state snapshot"), checkpointState)
	assert.FileExists(t, filepath.Join(workDir, checkpointStatsDumpFile))

	restoreMetadata, err = parseRestoreMetadata(&taskAPI.CreateTaskRequest{Checkpoint: checkpointDir})
	assert.NoError(t, err)
	assert.NotNil(t, restoreMetadata)
	assert.Equal(t, checkpointDir, restoreMetadata.checkpointPath)

	memoryPath, statePath, err := vc.ResolveVMRestoreSnapshotPaths(restoreMetadata.checkpointPath)
	assert.NoError(t, err)
	assert.Equal(t, checkpointMemoryPath, memoryPath)
	assert.Equal(t, checkpointStatePath, statePath)
}

// Formal containerd checkpoints are archived from the path provided to the shim.
// Keep this contract test at that archive boundary so metadata cannot be written
// only to a CRI-side directory and silently omitted from the descriptor payload.
func TestCheckpointFormalArtifactContainsRestoreMetadata(t *testing.T) {
	sandbox := newCheckpointSandbox()
	s, err := checkpointService(t, sandbox)
	assert.NoError(t, err)
	prepareCheckpointVMSnapshot(t, s)

	checkpointDir := t.TempDir()
	_, err = s.Checkpoint(context.Background(), checkpointRequest(t, checkpointDir, t.TempDir()))
	assert.NoError(t, err)

	artifactDir := t.TempDir()
	tar := archive.Diff(context.Background(), "", checkpointDir)
	defer tar.Close()
	_, err = archive.Apply(context.Background(), artifactDir, tar)
	assert.NoError(t, err)

	assert.FileExists(t, filepath.Join(artifactDir, checkpointConfigDumpFile))
	assert.FileExists(t, filepath.Join(artifactDir, "memory"))
	assert.FileExists(t, filepath.Join(artifactDir, "state"))

	restoreMetadata, err := parseRestoreMetadata(&taskAPI.CreateTaskRequest{Checkpoint: artifactDir})
	assert.NoError(t, err)
	assert.NotNil(t, restoreMetadata)
	assert.Equal(t, testContainerID, restoreMetadata.guestContainerID)
}

func newCheckpointSandbox() *vcmock.Sandbox {
	return &vcmock.Sandbox{
		MockID:     testSandboxID,
		PauseFunc:  func() error { return nil },
		SaveFunc:   func() error { return nil },
		ResumeFunc: func() error { return nil },
		StatusContainerFunc: func(contID string) (vc.ContainerStatus, error) {
			return vc.ContainerStatus{
				ID:        contID,
				StartTime: time.Unix(1700000000, 0),
				State:     vctypes.ContainerState{State: vctypes.StateRunning},
			}, nil
		},
		StatsContainerFunc: func(contID string) (vc.ContainerStats, error) {
			return vc.ContainerStats{}, nil
		},
	}
}

func TestCheckpointStatsFailureDoesNotFailSnapshot(t *testing.T) {
	statsErr := errors.New("agent reconnecting")
	sandbox := &vcmock.Sandbox{
		MockID:     testSandboxID,
		PauseFunc:  func() error { return nil },
		SaveFunc:   func() error { return nil },
		ResumeFunc: func() error { return nil },
		StatusContainerFunc: func(contID string) (vc.ContainerStatus, error) {
			return vc.ContainerStatus{
				ID:        contID,
				StartTime: time.Unix(1700000000, 0),
				State:     vctypes.ContainerState{State: vctypes.StateRunning},
			}, nil
		},
		StatsContainerFunc: func(contID string) (vc.ContainerStats, error) {
			return vc.ContainerStats{}, statsErr
		},
	}
	s, err := checkpointService(t, sandbox)
	assert.NoError(t, err)
	prepareCheckpointVMSnapshot(t, s)

	checkpointDir := t.TempDir()
	_, err = s.Checkpoint(context.Background(), checkpointRequest(t, checkpointDir, t.TempDir()))
	assert.NoError(t, err)
	assert.FileExists(t, filepath.Join(checkpointDir, "memory"))
	assert.FileExists(t, filepath.Join(checkpointDir, "state"))
	assert.NoFileExists(t, filepath.Join(checkpointDir, checkpointStatsDumpFile))
}

func TestCheckpointSaveFailureResumesVM(t *testing.T) {
	saveErr := errors.New("snapshot save failed")
	var resumeCalls int
	sandbox := &vcmock.Sandbox{
		MockID: testSandboxID,
		SaveFunc: func() error {
			return saveErr
		},
		ResumeFunc: func() error {
			resumeCalls++
			return nil
		},
	}
	s, err := checkpointService(t, sandbox)
	assert.NoError(t, err)

	_, err = s.Checkpoint(context.Background(), checkpointRequest(t, t.TempDir(), t.TempDir()))
	assert.ErrorIs(t, err, saveErr)
	assert.Equal(t, 1, resumeCalls)
}

func TestCheckpointRequiresContainer(t *testing.T) {
	s := &service{
		id:         testSandboxID,
		sandbox:    &vcmock.Sandbox{MockID: testSandboxID},
		containers: make(map[string]*container),
	}

	_, err := s.Checkpoint(context.Background(), &taskAPI.CheckpointTaskRequest{ID: testContainerID})
	assert.Error(t, err)
	assert.NotEmpty(t, err.Error())
}

func TestCopyCheckpointFileSkipsSameFile(t *testing.T) {
	path := filepath.Join(t.TempDir(), "memory")
	contents := []byte("memory snapshot")
	assert.NoError(t, os.WriteFile(path, contents, 0o600))

	assert.NoError(t, copyCheckpointFile(path, path))
	got, err := os.ReadFile(path)
	assert.NoError(t, err)
	assert.Equal(t, contents, got)
}

func TestCheckpointRejectsUnsupportedHypervisorBeforeSnapshot(t *testing.T) {
	var calls []string
	sandbox := &vcmock.Sandbox{
		MockID: testSandboxID,
		PauseFunc: func() error {
			calls = append(calls, "pause")
			return nil
		},
		SaveFunc: func() error {
			calls = append(calls, "save")
			return nil
		},
		ResumeFunc: func() error {
			calls = append(calls, "resume")
			return nil
		},
	}
	service, err := checkpointService(t, sandbox)
	assert.NoError(t, err)
	service.config.HypervisorType = vc.QemuHypervisor

	_, err = service.Checkpoint(context.Background(), checkpointRequest(t, t.TempDir(), t.TempDir()))
	assert.Error(t, err)
	assert.Contains(t, err.Error(), "checkpoint is not supported for hypervisor")
	assert.Empty(t, calls)
}

func TestCheckpointRejectsFirecrackerVirtioMemBeforePause(t *testing.T) {
	paused := false
	s, err := checkpointService(t, &vcmock.Sandbox{
		MockID: testSandboxID,
		StatusFunc: func() vc.SandboxStatus {
			return vc.SandboxStatus{Hypervisor: vc.FirecrackerHypervisor, HypervisorConfig: vc.HypervisorConfig{VirtioMem: true}}
		},
		PauseFunc: func() error {
			paused = true
			return errors.New("unexpected pause")
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	_, err = s.Checkpoint(context.Background(), checkpointRequest(t, t.TempDir(), t.TempDir()))
	if assert.Error(t, err) {
		assert.Contains(t, err.Error(), "virtio-mem")
	}
	assert.False(t, paused)
}

func TestCheckpointAllowsFirecrackerVirtioMemDisabledBySandbox(t *testing.T) {
	s, err := checkpointService(t, &vcmock.Sandbox{
		MockID: testSandboxID,
		StatusFunc: func() vc.SandboxStatus {
			return vc.SandboxStatus{Hypervisor: vc.FirecrackerHypervisor}
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	s.config.HypervisorConfig.VirtioMem = true
	assert.NoError(t, s.ensureCheckpointBackendSupported())
}

func TestCheckpointRejectsWritableRootfsBeforeSnapshot(t *testing.T) {
	var calls []string
	sandbox := &vcmock.Sandbox{
		MockID: testSandboxID,
		PauseFunc: func() error {
			calls = append(calls, "pause")
			return nil
		},
		SaveFunc: func() error {
			calls = append(calls, "save")
			return nil
		},
		ResumeFunc: func() error {
			calls = append(calls, "resume")
			return nil
		},
	}
	s, err := checkpointService(t, sandbox)
	assert.NoError(t, err)
	s.containers[testContainerID].spec = &specs.Spec{
		Root: &specs.Root{Readonly: false},
	}

	_, err = s.Checkpoint(context.Background(), checkpointRequest(t, t.TempDir(), t.TempDir()))
	assert.Error(t, err)
	assert.Contains(t, err.Error(), "writable rootfs is not supported")
	assert.Empty(t, calls)
}

func TestCheckpointFallsBackToRequestPath(t *testing.T) {
	sandbox := &vcmock.Sandbox{
		MockID:     testSandboxID,
		PauseFunc:  func() error { return nil },
		SaveFunc:   func() error { return nil },
		ResumeFunc: func() error { return nil },
		StatusContainerFunc: func(contID string) (vc.ContainerStatus, error) {
			return vc.ContainerStatus{
				ID:        contID,
				StartTime: time.Unix(1700000000, 0),
				State:     vctypes.ContainerState{State: vctypes.StateRunning},
			}, nil
		},
		StatsContainerFunc: func(contID string) (vc.ContainerStats, error) {
			return vc.ContainerStats{}, nil
		},
	}
	s, err := checkpointService(t, sandbox)
	assert.NoError(t, err)
	prepareCheckpointVMSnapshot(t, s)

	checkpointDir := t.TempDir()
	_, err = s.Checkpoint(context.Background(), &taskAPI.CheckpointTaskRequest{ID: testContainerID, Path: checkpointDir})
	assert.NoError(t, err)
	assert.FileExists(t, filepath.Join(checkpointDir, checkpointConfigDumpFile))
	assert.FileExists(t, filepath.Join(checkpointDir, checkpointStatsDumpFile))
}

func TestCheckpointWritesArtifactsToRequestedPath(t *testing.T) {
	sandbox := &vcmock.Sandbox{
		MockID:     testSandboxID,
		PauseFunc:  func() error { return nil },
		SaveFunc:   func() error { return nil },
		ResumeFunc: func() error { return nil },
		StatusContainerFunc: func(contID string) (vc.ContainerStatus, error) {
			return vc.ContainerStatus{
				ID:        contID,
				StartTime: time.Unix(1700000000, 0),
				State:     vctypes.ContainerState{State: vctypes.StateRunning},
			}, nil
		},
		StatsContainerFunc: func(contID string) (vc.ContainerStats, error) {
			return vc.ContainerStats{}, nil
		},
	}
	s, err := checkpointService(t, sandbox)
	assert.NoError(t, err)
	prepareCheckpointVMSnapshot(t, s)

	checkpointDir := t.TempDir()
	_, err = s.Checkpoint(context.Background(), &taskAPI.CheckpointTaskRequest{ID: testContainerID, Path: checkpointDir})
	assert.NoError(t, err)
	assert.FileExists(t, filepath.Join(checkpointDir, checkpointConfigDumpFile))
	assert.FileExists(t, filepath.Join(checkpointDir, checkpointSpecDumpFile))
	assert.FileExists(t, filepath.Join(checkpointDir, checkpointStatusDumpFile))
	assert.FileExists(t, filepath.Join(checkpointDir, checkpointStatusFile))
	assert.FileExists(t, filepath.Join(checkpointDir, "memory"))
	assert.FileExists(t, filepath.Join(checkpointDir, "state"))
	assert.FileExists(t, filepath.Join(checkpointDir, checkpointStatsDumpFile))
}
