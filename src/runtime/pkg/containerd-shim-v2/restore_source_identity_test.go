// SPDX-License-Identifier: Apache-2.0

package containerdshim

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"testing"

	taskAPI "github.com/containerd/containerd/api/runtime/task/v2"
	vc "github.com/kata-containers/kata-containers/src/runtime/virtcontainers"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/compatoci"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/vcmock"
	"github.com/stretchr/testify/require"
)

const checkpointSourceJSON = `{"sandbox_id":"old-sandbox","infra":{"guest_id":"old-infra","init_exec_token":"infra-init"},"workload":{"guest_id":"old-workload","init_exec_token":"workload-init"}}`

type restoreAdoptionSandbox struct {
	vc.VCSandbox
	validate func(*vc.RestoreSource) error
}

func (s *restoreAdoptionSandbox) ValidateRestoreSource(source *vc.RestoreSource) error {
	return s.validate(source)
}

func TestRestoreSourcePhaseTwoChecksBeforeAdoption(t *testing.T) {
	for _, mode := range []string{"matching", "conflicting", "missing-validator"} {
		t.Run(mode, func(t *testing.T) {
			s, existing, _ := standaloneRestoreFixture(t)
			spec, err := compatoci.ParseConfigJSON(existing.bundle)
			require.NoError(t, err)
			spec.Annotations = map[string]string{
				testContainerTypeAnnotation: testContainerTypeContainer,
				testSandboxIDAnnotation:     "new-sandbox",
				restoreIntentAnnotation:     "true",
			}
			raw, err := json.Marshal(spec)
			require.NoError(t, err)
			require.NoError(t, os.WriteFile(filepath.Join(existing.bundle, "config.json"), raw, 0o600))
			checkpoint := t.TempDir()
			require.NoError(t, os.WriteFile(filepath.Join(checkpoint, checkpointConfigDumpFile), []byte(`{"id":"old-workload","source":`+checkpointSourceJSON+`}`), 0o600))
			adopted, validated := false, false
			sandbox := &vcmock.Sandbox{MockID: "new-sandbox", AdoptRestoredContainerFunc: func(config vc.ContainerConfig, guestID string) (vc.VCContainer, error) {
				adopted = true
				require.Equal(t, "new-workload", config.ID)
				require.Equal(t, "old-workload", guestID)
				return &vcmock.Container{MockID: config.ID, MockProcess: vc.Process{Token: "workload-init", Pid: -1}}, nil
			}}
			s.sandbox = sandbox
			if mode != "missing-validator" {
				s.sandbox = &restoreAdoptionSandbox{VCSandbox: sandbox, validate: func(source *vc.RestoreSource) error {
					validated = true
					require.Equal(t, "old-sandbox", source.SandboxID)
					if mode == "conflicting" {
						return fmt.Errorf("source identity conflicts with restored VM")
					}
					return nil
				}}
			}
			c, err := create(context.Background(), s, &taskAPI.CreateTaskRequest{ID: "new-workload", Bundle: existing.bundle, Checkpoint: checkpoint})
			if mode == "matching" {
				require.NoError(t, err)
				require.True(t, validated, "validate persisted source before adoption")
				require.True(t, adopted)
				require.Equal(t, "new-workload", c.id)
				require.Equal(t, "workload-init", c.initProcessID())
			} else {
				require.ErrorContains(t, err, "source identity")
				require.False(t, adopted, "conflicting source must not consume the pending workload")
			}
		})
	}
}

func TestRestoreSourceStandaloneUsesInitTokenNotGuestID(t *testing.T) {
	s, existing, _ := standaloneRestoreFixture(t)
	checkpoint := t.TempDir()
	require.NoError(t, os.WriteFile(filepath.Join(checkpoint, checkpointConfigDumpFile), []byte(`{"id":"old-workload","source":`+checkpointSourceJSON+`}`), 0o600))
	bundle := existing.bundle
	// Reuse the real fixture bundle and only replace the external VM boundary's
	// expected identity: this test is about create()'s returned init routing.
	previous := testingImpl.CreateSandboxFunc
	t.Cleanup(func() { testingImpl.CreateSandboxFunc = previous })
	sandbox := s.sandbox
	s.sandbox = nil
	testingImpl.CreateSandboxFunc = func(_ context.Context, _ vc.SandboxConfig, _ func(context.Context) error) (vc.VCSandbox, error) {
		return sandbox, nil
	}
	c, err := create(context.Background(), s, &taskAPI.CreateTaskRequest{ID: "new-host-container", Bundle: bundle, Checkpoint: checkpoint})
	require.NoError(t, err)
	require.Equal(t, "workload-init", c.initProcessID())
	s.containers[c.id] = c
	require.Equal(t, c.id, taskContainerIDForGuestID(s, "old-workload"), "OOM IDs are guest container IDs, not init tokens")
}

type checkpointSourceSandbox struct {
	vc.VCSandbox
	source *vc.RestoreSource
}

func (s *checkpointSourceSandbox) GetRestoreSource(string) (*vc.RestoreSource, error) {
	return s.source, nil
}

func TestRestoreSourceCheckpointArtifactRetainsGuestIdentity(t *testing.T) {
	sandbox := newCheckpointSandbox()
	s, err := checkpointService(t, sandbox)
	require.NoError(t, err)
	prepareCheckpointVMSnapshot(t, s)
	var source vc.RestoreSource
	require.NoError(t, json.Unmarshal([]byte(checkpointSourceJSON), &source))
	s.sandbox = &checkpointSourceSandbox{VCSandbox: sandbox, source: &source}
	s.containers[testContainerID].cType = vc.PodContainer
	checkpoint := t.TempDir()
	_, err = s.Checkpoint(context.Background(), checkpointRequest(t, checkpoint, t.TempDir()))
	require.NoError(t, err)
	raw, err := os.ReadFile(filepath.Join(checkpoint, checkpointConfigDumpFile))
	require.NoError(t, err)
	var config checkpointConfigDump
	require.NoError(t, json.Unmarshal(raw, &config))
	require.Equal(t, "old-workload", config.ID)
	require.Equal(t, "old-workload", config.Name)
	require.Equal(t, &source, config.Source)
	metadata, err := parseRestoreMetadata(&taskAPI.CreateTaskRequest{Checkpoint: checkpoint})
	require.NoError(t, err)
	require.Equal(t, &source, metadata.source)
}

func TestRestoreSourceCheckpointRejectsMissingProviderBeforePause(t *testing.T) {
	sandbox := newCheckpointSandbox()
	paused := false
	sandbox.PauseFunc = func() error { paused = true; return nil }
	s, err := checkpointService(t, sandbox)
	require.NoError(t, err)
	s.containers[testContainerID].cType = vc.PodContainer
	_, err = s.Checkpoint(context.Background(), checkpointRequest(t, t.TempDir(), t.TempDir()))
	require.ErrorContains(t, err, "source identity")
	require.False(t, paused)
}

func TestRestoreSourceRejectsConflictingMetadata(t *testing.T) {
	checkpoint := t.TempDir()
	require.NoError(t, os.WriteFile(filepath.Join(checkpoint, checkpointConfigDumpFile), []byte(`{"id":"different-workload","source":`+checkpointSourceJSON+`}`), 0o600))
	_, err := parseRestoreMetadata(&taskAPI.CreateTaskRequest{Checkpoint: checkpoint})
	require.ErrorContains(t, err, "source identity")
}

func TestRestoreSourceCRIRejectsMissingBeforeSandboxCreate(t *testing.T) {
	s, c, _ := standaloneRestoreFixture(t)
	spec, err := compatoci.ParseConfigJSON(c.bundle)
	require.NoError(t, err)
	spec.Annotations = map[string]string{testContainerTypeAnnotation: testContainerTypeSandbox}
	raw, err := json.Marshal(spec)
	require.NoError(t, err)
	require.NoError(t, os.WriteFile(filepath.Join(c.bundle, "config.json"), raw, 0o600))
	checkpoint := t.TempDir()
	require.NoError(t, os.WriteFile(filepath.Join(checkpoint, checkpointConfigDumpFile), []byte(`{"id":"old-guest-container"}`), 0o600))
	called := false
	previous := testingImpl.CreateSandboxFunc
	t.Cleanup(func() { testingImpl.CreateSandboxFunc = previous })
	sandbox := s.sandbox
	s.sandbox = nil
	testingImpl.CreateSandboxFunc = func(_ context.Context, _ vc.SandboxConfig, _ func(context.Context) error) (vc.VCSandbox, error) {
		called = true
		return sandbox, nil
	}
	_, err = create(context.Background(), s, &taskAPI.CreateTaskRequest{ID: "new-host-container", Bundle: c.bundle, Checkpoint: checkpoint})
	require.ErrorContains(t, err, "source identity")
	require.False(t, called)
}
