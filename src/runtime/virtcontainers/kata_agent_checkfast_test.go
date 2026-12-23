// Copyright (c) 2026 Bocloud
// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"context"
	"errors"
	"io"
	"net"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	"github.com/containerd/ttrpc"
	pb "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/agent/protocols/grpc"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/mock"
	"github.com/stretchr/testify/require"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

type checkFastAgent struct {
	pb.HealthService
	mu          sync.Mutex
	checks      int
	sequence    []error
	alwaysClose bool
	close       func()
}

func (a *checkFastAgent) Check(ctx context.Context, _ *pb.CheckRequest) (*pb.HealthCheckResponse, error) {
	a.mu.Lock()
	index := a.checks
	a.checks++
	var err error
	if a.alwaysClose {
		err = io.EOF
	} else if index < len(a.sequence) {
		err = a.sequence[index]
	}
	close := a.close
	a.mu.Unlock()

	switch {
	case errors.Is(err, context.DeadlineExceeded):
		<-ctx.Done()
		return nil, ctx.Err()
	case errors.Is(err, io.EOF):
		if close != nil {
			close()
		}
		return nil, io.EOF
	case err != nil:
		return nil, err
	default:
		return &pb.HealthCheckResponse{}, nil
	}
}

func (a *checkFastAgent) Version(context.Context, *pb.CheckRequest) (*pb.VersionCheckResponse, error) {
	return &pb.VersionCheckResponse{}, nil
}

type checkFastListener struct {
	net.Listener
	mu   sync.Mutex
	conn net.Conn
}

func (l *checkFastListener) Accept() (net.Conn, error) {
	conn, err := l.Listener.Accept()
	if err == nil {
		l.mu.Lock()
		l.conn = conn
		l.mu.Unlock()
	}
	return conn, err
}

func (l *checkFastListener) closeConnection() {
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.conn != nil {
		_ = l.conn.Close()
	}
}

func newCheckFastAgent(t *testing.T, agent *checkFastAgent) (*kataAgent, context.Context) {
	t.Helper()
	url, err := mock.GenerateKataMockHybridVSock()
	require.NoError(t, err)
	t.Cleanup(func() { require.NoError(t, mock.RemoveKataMockHybridVSock(url)) })
	listener, err := net.Listen("unix", strings.TrimPrefix(url, mock.VSockPrefix))
	require.NoError(t, err)
	tracked := &checkFastListener{Listener: listener}
	agent.close = tracked.closeConnection
	server, err := ttrpc.NewServer()
	require.NoError(t, err)
	pb.RegisterHealthService(server, agent)
	go server.Serve(context.Background(), tracked)
	t.Cleanup(func() { require.NoError(t, server.Close()) })

	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	t.Cleanup(cancel)
	k := &kataAgent{ctx: ctx, keepConn: true, state: KataAgentState{URL: url}}
	t.Cleanup(func() { _ = k.disconnect(context.Background()) })
	return k, ctx
}

func restoreCheckFastTiming(t *testing.T) {
	originalProbe, originalTotal := checkFastProbeTimeout, checkFastTotalTimeout
	originalConnect := checkFastConnectTimeout
	originalInitial, originalMax := checkFastInitialBackoff, checkFastMaxBackoff
	t.Cleanup(func() {
		checkFastProbeTimeout, checkFastTotalTimeout = originalProbe, originalTotal
		checkFastConnectTimeout = originalConnect
		checkFastInitialBackoff, checkFastMaxBackoff = originalInitial, originalMax
	})
	checkFastProbeTimeout = 5 * time.Millisecond
	checkFastTotalTimeout = 150 * time.Millisecond
	checkFastInitialBackoff = time.Millisecond
	checkFastMaxBackoff = 4 * time.Millisecond
}

func TestCheckFastTimingDefaults(t *testing.T) {
	require.Equal(t, 25*time.Second, checkFastTotalTimeout)
	require.Equal(t, 2*time.Second, checkFastConnectTimeout)
}

func TestCheckFastConnectTimeoutAllowsRetryWithinBudget(t *testing.T) {
	restoreCheckFastTiming(t)
	checkFastTotalTimeout = 30 * time.Millisecond
	checkFastConnectTimeout = 2 * time.Millisecond
	checkFastInitialBackoff = time.Millisecond
	checkFastMaxBackoff = time.Millisecond

	k := &kataAgent{
		ctx:   context.Background(),
		state: KataAgentState{URL: "invalid://agent"},
	}

	start := time.Now()
	err := k.checkFast(context.Background())
	require.Error(t, err)
	require.NotContains(t, err.Error(), "after 1 attempts")
	require.Less(t, time.Since(start), 500*time.Millisecond)
}

func TestCheckFastRetriesTimeoutAndReset(t *testing.T) {
	restoreCheckFastTiming(t)
	agent := &checkFastAgent{sequence: []error{context.DeadlineExceeded, io.EOF}}
	k, ctx := newCheckFastAgent(t, agent)

	require.NoError(t, k.checkFast(ctx))
	agent.mu.Lock()
	checks := agent.checks
	agent.mu.Unlock()
	require.Equal(t, 3, checks)
	require.GreaterOrEqual(t, k.clientGen.Load(), uint64(2))
}

func TestCheckFastReturnsLastErrorAfterBudget(t *testing.T) {
	restoreCheckFastTiming(t)
	agent := &checkFastAgent{alwaysClose: true}
	k, ctx := newCheckFastAgent(t, agent)

	err := k.checkFast(ctx)
	require.Error(t, err)
	require.Contains(t, err.Error(), "attempts")
	require.True(t, isConnResetErr(err) || strings.Contains(err.Error(), "ttrpc: closed"), "got: %v", err)
	agent.mu.Lock()
	checks := agent.checks
	agent.mu.Unlock()
	require.GreaterOrEqual(t, checks, 2)
}

func TestCheckFastDoesNotRetryAgentRejection(t *testing.T) {
	restoreCheckFastTiming(t)
	agent := &checkFastAgent{sequence: []error{status.Error(codes.PermissionDenied, "check denied")}}
	k, ctx := newCheckFastAgent(t, agent)

	err := k.checkFast(ctx)
	require.Equal(t, codes.PermissionDenied, status.Code(err))
	agent.mu.Lock()
	checks := agent.checks
	agent.mu.Unlock()
	require.Equal(t, 1, checks)
}

func TestIsConnResetErrBoundaries(t *testing.T) {
	require.False(t, isConnResetErr(io.EOF))
	require.True(t, isConnResetErr(syscall.ECONNRESET))
	require.True(t, isConnResetErr(io.ErrUnexpectedEOF))
}
