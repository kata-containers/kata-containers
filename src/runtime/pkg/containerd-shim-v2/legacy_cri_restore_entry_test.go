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

// The legacy direct-CRI restore (historically ea60b32f6c, r5 evidence) reaches
// its own shim carrying CRI pod-container annotations. It must dispatch as a
// standalone single-container VM restore, not as phase-two adoption into a
// sandbox that was never restored.
func TestLegacyCRIRestoreWorkloadDispatchesStandalone(t *testing.T) {
	s, existing, _ := standaloneRestoreFixture(t)

	// Rewrite the fixture bundle to the real annotation set the historical
	// restore container carried (r5 log: container-type=container plus the
	// restore marker), keeping a sandbox-id annotation present.
	spec, err := compatoci.ParseConfigJSON(existing.bundle)
	require.NoError(t, err)
	spec.Annotations = map[string]string{
		testContainerTypeAnnotation: testContainerTypeContainer,
		testSandboxIDAnnotation:     "old-sandbox",
		restoreIntentAnnotation:     "true",
	}
	raw, err := json.Marshal(spec)
	require.NoError(t, err)
	require.NoError(t, os.WriteFile(filepath.Join(existing.bundle, "config.json"), raw, 0o600))

	// A checkpoint dump without source metadata is the historical format;
	// the fixture's sandbox must be reused by the standalone dispatch.
	checkpoint := t.TempDir()
	require.NoError(t, os.WriteFile(filepath.Join(checkpoint, checkpointConfigDumpFile), []byte(`{"id":"old-guest-container"}`), 0o600))

	previousCreate := testingImpl.CreateSandboxFunc
	t.Cleanup(func() { testingImpl.CreateSandboxFunc = previousCreate })
	sandbox := s.sandbox
	s.sandbox = nil
	testingImpl.CreateSandboxFunc = func(_ context.Context, cfg vc.SandboxConfig, _ func(context.Context) error) (vc.VCSandbox, error) {
		require.NotNil(t, cfg.RestoreConfig)
		require.False(t, cfg.RestoreConfig.DeferWorkloadAdoption)
		return sandbox, nil
	}

	c, err := create(context.Background(), s, &taskAPI.CreateTaskRequest{ID: "new-host-container", Bundle: existing.bundle, Checkpoint: checkpoint})
	require.NoError(t, err)
	require.Equal(t, vc.SingleContainer, c.cType)
	require.True(t, c.restored)
	require.Equal(t, "old-guest-container", c.guestProcessID)
}

// The same CRI pod-container annotations WITHOUT a checkpoint stay ordinary:
// dispatch must still fail on the missing sandbox rather than fabricating a
// VM restore.
func TestLegacyCRIRestoreWorkloadWithoutCheckpointStaysPodContainer(t *testing.T) {
	s, existing, _ := standaloneRestoreFixture(t)
	spec, err := compatoci.ParseConfigJSON(existing.bundle)
	require.NoError(t, err)
	spec.Annotations = map[string]string{
		testContainerTypeAnnotation: testContainerTypeContainer,
		testSandboxIDAnnotation:     "old-sandbox",
		restoreIntentAnnotation:     "true",
	}
	raw, err := json.Marshal(spec)
	require.NoError(t, err)
	require.NoError(t, os.WriteFile(filepath.Join(existing.bundle, "config.json"), raw, 0o600))

	s.sandbox = nil
	_, err = create(context.Background(), s, &taskAPI.CreateTaskRequest{ID: "new-host-container", Bundle: existing.bundle})
	// The marker without a checkpoint path must fail closed in request
	// validation, never reach any dispatch.
	require.ErrorContains(t, err, "requires a checkpoint path")
}

// Inside a sandbox shim (phase two), the pod-container restore request keeps
// its existing ValidateRestoreSource dispatch — the legacy standalone rewrite
// must not hijack it.
func TestLegacyCRIRestoreDoesNotHijackPhaseTwo(t *testing.T) {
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
	require.NoError(t, os.WriteFile(filepath.Join(checkpoint, checkpointConfigDumpFile), []byte(
		`{"id":"old-workload","source":{"sandbox_id":"old-sandbox","infra":{"guest_id":"old-infra","init_exec_token":"infra-init"},"workload":{"guest_id":"old-workload","init_exec_token":"workload-init"}}}`), 0o600))

	conflict := &vcmock.Sandbox{MockID: "new-sandbox"}
	s.sandbox = &restoreAdoptionSandbox{VCSandbox: conflict, validate: func(*vc.RestoreSource) error {
		return fmt.Errorf("source identity conflicts with restored VM")
	}}
	_, err = create(context.Background(), s, &taskAPI.CreateTaskRequest{ID: "new-workload", Bundle: existing.bundle, Checkpoint: checkpoint})
	require.ErrorContains(t, err, "source identity")
}

// Run-5 evidence (21-rerun2-configdump-content.json): Checkpoint() on a
// PodContainer always embeds RestoreSource identity in config.dump — the same
// export serves both protocols and cannot signal which restore path will
// consume it. A standalone dispatch receiving a source-bearing checkpoint must
// therefore DISCARD the source (standalone restore adopts nothing; the host
// task binds via config.dump id) rather than refuse the checkpoint, or every
// direct-CRI checkpoint produced today becomes unrestorable.
func TestLegacyCRIRestoreDiscardsSourceIdentity(t *testing.T) {
	s, existing, _ := standaloneRestoreFixture(t)
	spec, err := compatoci.ParseConfigJSON(existing.bundle)
	require.NoError(t, err)
	spec.Annotations = map[string]string{
		testContainerTypeAnnotation: testContainerTypeContainer,
		testSandboxIDAnnotation:     "old-sandbox",
		restoreIntentAnnotation:     "true",
	}
	raw, err := json.Marshal(spec)
	require.NoError(t, err)
	require.NoError(t, os.WriteFile(filepath.Join(existing.bundle, "config.json"), raw, 0o600))

	checkpoint := t.TempDir()
	require.NoError(t, os.WriteFile(filepath.Join(checkpoint, checkpointConfigDumpFile), []byte(
		`{"id":"old-workload","source":{"sandbox_id":"old-sandbox","infra":{"guest_id":"old-infra","init_exec_token":"infra-init"},"workload":{"guest_id":"old-workload","init_exec_token":"workload-init"}}}`), 0o600))

	previousCreate := testingImpl.CreateSandboxFunc
	t.Cleanup(func() { testingImpl.CreateSandboxFunc = previousCreate })
	sandbox := s.sandbox
	s.sandbox = nil
	testingImpl.CreateSandboxFunc = func(_ context.Context, cfg vc.SandboxConfig, _ func(context.Context) error) (vc.VCSandbox, error) {
		require.NotNil(t, cfg.RestoreConfig)
		// The source identity must be dropped: a standalone VM restores the
		// checkpoint's own guest, it does not adopt into a two-phase sandbox.
		require.Nil(t, cfg.RestoreConfig.Source)
		require.Equal(t, "old-workload", cfg.RestoreConfig.PendingWorkloadGuestID)
		require.False(t, cfg.RestoreConfig.DeferWorkloadAdoption)
		return sandbox, nil
	}

	c, err := create(context.Background(), s, &taskAPI.CreateTaskRequest{ID: "new-host-container", Bundle: existing.bundle, Checkpoint: checkpoint})
	require.NoError(t, err)
	require.Equal(t, vc.SingleContainer, c.cType)
	require.True(t, c.restored)
}
