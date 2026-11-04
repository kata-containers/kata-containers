// Copyright (c) 2026 Bocloud
// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"context"
	"testing"

	"github.com/stretchr/testify/require"
)

func TestCheckpointSandboxCanceledStreamDoesNotReconnect(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	k := &kataAgent{ctx: ctx, keepConn: true}
	_, err := k.readProcessStderr(context.Background(), &Container{id: "workload"}, "init", make([]byte, 16))
	require.ErrorIs(t, err, context.Canceled, "background stream reads must respect sandbox shutdown")
}
