// Copyright (c) 2026 Bocloud
// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"bufio"
	"context"
	"io"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/containerd/ttrpc"
	pb "github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/agent/protocols/grpc"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/mock"
	"github.com/stretchr/testify/require"
	"google.golang.org/protobuf/types/known/emptypb"
)

type teardownOOMAgent struct {
	pb.AgentServiceService
	waiting chan struct{}
	release chan struct{}
}

func (a *teardownOOMAgent) GetOOMEvent(context.Context, *pb.GetOOMEventRequest) (*pb.OOMEvent, error) {
	select {
	case a.waiting <- struct{}{}:
		<-a.release
	default:
	}
	return &pb.OOMEvent{ContainerId: "workload"}, nil
}

func (*teardownOOMAgent) DestroySandbox(context.Context, *pb.DestroySandboxRequest) (*emptypb.Empty, error) {
	return &emptypb.Empty{}, nil
}

func TestKataAgentDestroyStopsOOMReconnect(t *testing.T) {
	url, err := mock.GenerateKataMockHybridVSock()
	require.NoError(t, err)
	defer mock.RemoveKataMockHybridVSock(url)
	listener, err := net.Listen("unix", strings.TrimPrefix(url, mock.VSockPrefix))
	require.NoError(t, err)
	defer listener.Close()
	tracked := &checkpointResumeListener{Listener: listener}
	server, err := ttrpc.NewServer()
	require.NoError(t, err)
	defer server.Close()
	guest := &teardownOOMAgent{waiting: make(chan struct{}), release: make(chan struct{})}
	defer close(guest.release)
	pb.RegisterAgentServiceService(server, guest)
	go server.Serve(context.Background(), tracked)

	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	k := &kataAgent{ctx: ctx, keepConn: true, dialTimout: 3, state: KataAgentState{URL: url}}
	defer k.disconnect(ctx)
	require.NoError(t, k.connect(ctx))

	// Force a transport reset while the sandbox is alive. The event must
	// still be delivered on a replacement connection.
	tracked.closeConnection()
	id, err := k.getOOMEvent(ctx)
	require.NoError(t, err)
	require.Equal(t, "workload", id)

	oomDone := make(chan error, 1)
	go func() {
		_, err := k.getOOMEvent(ctx)
		oomDone <- err
	}()
	select {
	case <-guest.waiting:
	case <-ctx.Done():
		t.Fatal("OOM request never reached the guest")
	}
	require.NoError(t, k.stopSandbox(ctx, nil))
	// Model VMM exit: the guest transport and listening socket disappear.
	require.NoError(t, listener.Close())
	tracked.closeConnection()
	select {
	case err := <-oomDone:
		require.Error(t, err)
	case <-time.After(time.Second):
		t.Fatal("OOM watcher is still reconnecting after guest destroy")
	}
}

func TestKataAgentStopSandboxDialsWithoutSharedClient(t *testing.T) {
	url, err := mock.GenerateKataMockHybridVSock()
	require.NoError(t, err)
	defer mock.RemoveKataMockHybridVSock(url)
	listener, err := net.Listen("unix", strings.TrimPrefix(url, mock.VSockPrefix))
	require.NoError(t, err)
	defer listener.Close()
	server, err := ttrpc.NewServer()
	require.NoError(t, err)
	defer server.Close()
	pb.RegisterAgentServiceService(server, &teardownOOMAgent{})
	go server.Serve(context.Background(), listener)

	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	// Short-lived agent connections leave no cached client between RPCs.
	k := &kataAgent{ctx: ctx, state: KataAgentState{URL: url}}
	require.NoError(t, k.stopSandbox(ctx, nil), "DestroySandbox must still reach a responsive guest")
	require.ErrorIs(t, k.connect(ctx), context.Canceled, "ordinary RPCs must not reopen the transport after Stop")
}

func TestKataAgentStopSandboxCancelsReconnectDial(t *testing.T) {
	// A short path matters for the Unix socket's address length limit.
	dir, err := os.MkdirTemp("", "kata-agent-stop-")
	require.NoError(t, err)
	t.Cleanup(func() { os.RemoveAll(dir) })
	path := filepath.Join(dir, "agent.sock")
	listener, err := net.ListenUnix("unix", &net.UnixAddr{Name: path, Net: "unix"})
	require.NoError(t, err)
	t.Cleanup(func() { listener.Close() })

	acceptConnect := func() *net.UnixConn {
		t.Helper()
		deadline := time.Now().Add(2 * time.Second)
		require.NoError(t, listener.SetDeadline(deadline))
		conn, err := listener.AcceptUnix()
		require.NoError(t, err)
		t.Cleanup(func() { conn.Close() })
		require.NoError(t, conn.SetReadDeadline(deadline))
		line, err := bufio.NewReader(conn).ReadString('\n')
		require.NoError(t, err)
		require.Equal(t, "CONNECT 1024\n", line)
		return conn
	}

	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	k := &kataAgent{ctx: ctx, keepConn: true, dialTimout: 30, state: KataAgentState{URL: "hvsock://" + path + ":1024"}}
	initialDone := make(chan error, 1)
	go func() { initialDone <- k.connect(ctx) }()
	first := acceptConnect()
	_, err = first.Write([]byte("OK 1\n"))
	require.NoError(t, err)
	require.NoError(t, <-initialDone)

	reconnectDone := make(chan error, 1)
	go func() { reconnectDone <- k.reconnectAtGen(ctx, 0) }()
	second := acceptConnect() // Observe the actual second CONNECT, but do not reply.
	require.NoError(t, first.Close())

	stopDone := make(chan error, 1)
	go func() { stopDone <- k.stopSandbox(ctx, nil) }()
	select {
	case err := <-stopDone:
		require.ErrorIs(t, err, context.DeadlineExceeded, "the bounded destroy dial could not reach the guest")
	case <-time.After(time.Second):
		t.Fatal("stopSandbox remained blocked behind a reconnect dial")
	}
	select {
	case err := <-reconnectDone:
		require.ErrorIs(t, err, context.Canceled)
	case <-time.After(time.Second):
		t.Fatal("reconnect dial did not observe sandbox teardown cancellation")
	}
	require.NoError(t, second.SetReadDeadline(time.Now().Add(time.Second)))
	var b [1]byte
	_, err = second.Read(b[:])
	require.ErrorIs(t, err, io.EOF)
}
