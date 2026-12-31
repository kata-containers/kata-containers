// Copyright (c) 2026 Bocloud
// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"context"
	"testing"

	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
	"github.com/stretchr/testify/require"
)

// The guest wait is external; retain the real Container.wait state gate while
// supplying a deterministic process exit instead of starting a guest VM.
type checkpointWaitAgent struct {
	mockAgent
}

func (*checkpointWaitAgent) waitProcess(context.Context, *Container, string) (int32, error) {
	return 42, nil
}

func TestCheckpointPausedContainerWaitPreservesRealExit(t *testing.T) {
	c := &Container{
		state: types.ContainerState{State: types.StatePaused},
		sandbox: &Sandbox{
			state: types.SandboxState{State: types.StateRunning},
			agent: &checkpointWaitAgent{},
		},
	}

	exit, err := c.wait(context.Background(), "init")
	require.NoError(t, err, "a paused container remains eligible for process wait")
	require.Equal(t, int32(42), exit, "preserve the guest's real exit status")
	require.Equal(t, types.StatePaused, c.state.State, "waiting must not resume the container")
}
