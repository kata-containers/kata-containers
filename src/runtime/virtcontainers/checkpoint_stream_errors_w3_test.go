// Copyright (c) 2026 Bocloud
// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"context"
	"errors"
	"testing"
	"time"

	kataclient "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/agent/protocols/client"
	grpc "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/agent/protocols/grpc"
	"github.com/stretchr/testify/require"
)

type checkpointStreamClient struct {
	grpc.AgentServiceService
	read readFn
}

func (c *checkpointStreamClient) ReadStdout(ctx context.Context, req *grpc.ReadStreamRequest) (*grpc.ReadStreamResponse, error) {
	return c.read(ctx, req)
}

func TestCheckpointStreamPreservesAgentError(t *testing.T) {
	want := errors.New("guest process no longer exists")
	calls := 0
	client := &checkpointStreamClient{read: func(context.Context, *grpc.ReadStreamRequest) (*grpc.ReadStreamResponse, error) {
		calls++
		return nil, want
	}}
	k := &kataAgent{ctx: context.Background(), keepConn: true, client: &kataclient.AgentClient{AgentServiceClient: client}}
	_, err := k.readProcessStdout(context.Background(), &Container{id: "workload"}, "init", make([]byte, 16))
	require.ErrorIs(t, err, want)
	require.Equal(t, 1, calls)
	require.Zero(t, k.clientGen.Load(), "real guest errors must not reconnect")
}

func TestCheckpointStreamInFlightCancellation(t *testing.T) {
	for _, sandboxCancel := range []bool{false, true} {
		t.Run(map[bool]string{false: "caller", true: "sandbox"}[sandboxCancel], func(t *testing.T) {
			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()
			started := make(chan struct{})
			client := &checkpointStreamClient{read: func(ctx context.Context, _ *grpc.ReadStreamRequest) (*grpc.ReadStreamResponse, error) {
				close(started)
				<-ctx.Done()
				return nil, ctx.Err()
			}}
			k := &kataAgent{ctx: context.Background(), keepConn: true, client: &kataclient.AgentClient{AgentServiceClient: client}}
			caller := ctx
			if sandboxCancel {
				k.ctx, caller = ctx, context.Background()
			}
			result := make(chan error, 1)
			go func() {
				_, err := k.readProcessStdout(caller, &Container{id: "workload"}, "init", make([]byte, 16))
				result <- err
			}()
			select {
			case <-started:
			case <-time.After(time.Second):
				t.Fatal("stream read did not start")
			}
			cancel()
			select {
			case err := <-result:
				require.ErrorIs(t, err, context.Canceled)
			case <-time.After(time.Second):
				t.Fatal("in-flight read did not observe cancellation")
			}
			require.Zero(t, k.clientGen.Load())
		})
	}
}
