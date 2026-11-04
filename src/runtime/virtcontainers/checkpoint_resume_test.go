// Copyright (c) 2026 Bocloud
// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"context"
	"net"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/containerd/ttrpc"
	pb "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/agent/protocols/grpc"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/mock"
	"github.com/stretchr/testify/require"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/types/known/emptypb"
)

type checkpointResumeAgent struct {
	pb.AgentServiceService
	mu          sync.Mutex
	paused      bool
	resumeErr   error
	resetResume int
	closeConn   func()
}

type checkpointResumeListener struct {
	net.Listener
	mu   sync.Mutex
	conn net.Conn
}

func (l *checkpointResumeListener) Accept() (net.Conn, error) {
	conn, err := l.Listener.Accept()
	if err == nil {
		l.mu.Lock()
		l.conn = conn
		l.mu.Unlock()
	}
	return conn, err
}

func (l *checkpointResumeListener) closeConnection() {
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.conn != nil {
		l.conn.Close()
	}
}

func (a *checkpointResumeAgent) PauseContainer(_ context.Context, r *pb.PauseContainerRequest) (*emptypb.Empty, error) {
	if r.ContainerId != "snapshot-guest" {
		return nil, status.Error(codes.NotFound, "guest container not found")
	}
	a.mu.Lock()
	defer a.mu.Unlock()
	a.paused = true
	return &emptypb.Empty{}, nil
}

func (a *checkpointResumeAgent) ResumeContainer(_ context.Context, r *pb.ResumeContainerRequest) (*emptypb.Empty, error) {
	if r.ContainerId != "snapshot-guest" {
		return nil, status.Error(codes.NotFound, "guest container not found")
	}
	a.mu.Lock()
	defer a.mu.Unlock()
	if a.resumeErr != nil {
		return nil, a.resumeErr
	}
	if a.resetResume > 0 {
		a.resetResume--
		a.closeConn()
		return nil, status.Error(codes.Unavailable, "agent transport reset")
	}
	a.paused = false
	return &emptypb.Empty{}, nil
}

func newCheckpointResumeAgent(t *testing.T, agent *checkpointResumeAgent) (*kataAgent, context.Context) {
	t.Helper()
	url, err := mock.GenerateKataMockHybridVSock()
	require.NoError(t, err)
	t.Cleanup(func() { require.NoError(t, mock.RemoveKataMockHybridVSock(url)) })
	listener, err := net.Listen("unix", strings.TrimPrefix(url, mock.VSockPrefix))
	require.NoError(t, err)
	server, err := ttrpc.NewServer()
	require.NoError(t, err)
	pb.RegisterAgentServiceService(server, agent)
	tracked := &checkpointResumeListener{Listener: listener}
	agent.closeConn = tracked.closeConnection
	go server.Serve(context.Background(), tracked)
	t.Cleanup(func() { require.NoError(t, server.Close()) })

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	t.Cleanup(cancel)
	k := &kataAgent{ctx: ctx, keepConn: true, state: KataAgentState{URL: url}}
	require.NoError(t, k.connect(ctx))
	t.Cleanup(func() { require.NoError(t, k.disconnect(context.Background())) })
	return k, ctx
}

// A source Resume must heal the stale agent transport left by a VM snapshot,
// while continuing to address the guest identity rather than the host Task ID.
func TestCheckpointResumeReopensClosedAgentConnection(t *testing.T) {
	agent := &checkpointResumeAgent{}
	k, ctx := newCheckpointResumeAgent(t, agent)
	container := Container{id: "host-task", guestID: "snapshot-guest"}
	for generation := 0; generation < 3; generation++ {
		require.NoError(t, k.pauseContainer(ctx, nil, container))
		require.NoError(t, k.client.Close())
		require.NoError(t, k.resumeContainer(ctx, nil, container))
		agent.mu.Lock()
		paused := agent.paused
		agent.mu.Unlock()
		require.False(t, paused, "source guest must be thawed after transport recovery")
	}
}

// If both the stale transport and its replacement reset, Resume must return
// rather than repeatedly replaying a non-idempotent request under the shim lock.
func TestCheckpointResumeStopsAfterRepeatedTransportReset(t *testing.T) {
	agent := &checkpointResumeAgent{resetResume: 3}
	k, ctx := newCheckpointResumeAgent(t, agent)
	container := Container{id: "host-task", guestID: "snapshot-guest"}
	require.NoError(t, k.pauseContainer(ctx, nil, container))
	err := k.resumeContainer(ctx, nil, container)
	require.Error(t, err, "persistent transport resets must not be hidden by unbounded retries")
	require.True(t, isConnResetErr(err))
	agent.mu.Lock()
	paused := agent.paused
	agent.mu.Unlock()
	require.True(t, paused, "an unconfirmed resume must not be reported as a successful thaw")
}

func TestCheckpointResumePreservesAgentRejection(t *testing.T) {
	agent := &checkpointResumeAgent{resumeErr: status.Error(codes.PermissionDenied, "resume denied")}
	k, ctx := newCheckpointResumeAgent(t, agent)
	container := Container{id: "host-task", guestID: "snapshot-guest"}
	require.NoError(t, k.pauseContainer(ctx, nil, container))
	err := k.resumeContainer(ctx, nil, container)
	require.Equal(t, codes.PermissionDenied, status.Code(err))
	agent.mu.Lock()
	paused := agent.paused
	agent.mu.Unlock()
	require.True(t, paused, "an agent rejection must not be reported as a successful Resume")
}
