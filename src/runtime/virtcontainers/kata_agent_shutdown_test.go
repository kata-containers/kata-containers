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
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/pkg/rootless"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
	"github.com/stretchr/testify/require"
	"google.golang.org/grpc/codes"
	grpcStatus "google.golang.org/grpc/status"
	"google.golang.org/protobuf/types/known/emptypb"
)

type shutdownAgentService struct {
	mock.HybridVSockTTRPCMockImp
	destroyErr error
}

func (s *shutdownAgentService) DestroySandbox(context.Context, *pb.DestroySandboxRequest) (*emptypb.Empty, error) {
	if s.destroyErr != nil {
		return nil, s.destroyErr
	}
	return &emptypb.Empty{}, nil
}

func newShutdownAgent(t *testing.T, destroyErr error) (*kataAgent, context.Context, *ttrpc.Server) {
	t.Helper()
	url, err := mock.GenerateKataMockHybridVSock()
	require.NoError(t, err)
	t.Cleanup(func() { require.NoError(t, mock.RemoveKataMockHybridVSock(url)) })
	listener, err := net.Listen("unix", strings.TrimPrefix(url, mock.VSockPrefix))
	require.NoError(t, err)
	service := &shutdownAgentService{destroyErr: destroyErr}
	server, err := ttrpc.NewServer()
	require.NoError(t, err)
	pb.RegisterAgentServiceService(server, service)
	pb.RegisterHealthService(server, service)
	go server.Serve(context.Background(), listener)
	t.Cleanup(func() {
		_ = listener.Close()
		_ = server.Close()
	})

	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	t.Cleanup(cancel)
	k := &kataAgent{ctx: ctx, keepConn: true, state: KataAgentState{URL: url}}
	t.Cleanup(func() { _ = k.disconnect(context.Background()) })
	return k, ctx, server
}

func TestKataAgentStopSandboxPermanentlyDisablesReconnect(t *testing.T) {
	for _, tc := range []struct {
		name       string
		destroyErr error
	}{
		{name: "success"},
		{name: "failure", destroyErr: grpcStatus.Error(codes.Internal, "destroy failed")},
	} {
		t.Run(tc.name, func(t *testing.T) {
			k, ctx, server := newShutdownAgent(t, tc.destroyErr)
			err := k.stopSandbox(ctx, nil)
			if tc.destroyErr == nil {
				require.NoError(t, err)
			} else {
				require.Error(t, err)
			}
			require.True(t, k.stopped.Load())

			_ = server.Close()
			require.NoError(t, k.client.Close())
			start := time.Now()
			_, err = k.sendReqWithReconnect(context.Background(), &pb.CheckRequest{})
			require.Error(t, err)
			require.Contains(t, err.Error(), "Agent stopped")
			start = time.Now()
			require.NoError(t, k.disconnect(context.Background()))
			require.Less(t, time.Since(start), 100*time.Millisecond)

			err = k.reconnectAtGen(context.Background(), k.clientGen.Load())
			require.Error(t, err)
			require.Contains(t, err.Error(), "Agent stopped")

			err = k.connect(context.Background())
			require.Error(t, err)
			require.Contains(t, err.Error(), "Agent stopped")
		})
	}
}

func TestKataAgentMarkDeadStillReconnects(t *testing.T) {
	k, ctx, _ := newShutdownAgent(t, nil)
	require.NoError(t, k.connect(ctx))
	k.markDead(ctx)
	require.True(t, k.dead)
	require.NoError(t, k.reconnectAtGen(ctx, k.clientGen.Load()))
	require.False(t, k.dead)
	require.NotNil(t, k.client)
}

type deleteTrackingHypervisor struct {
	mockHypervisor
	mu    sync.Mutex
	calls []string
}

func (h *deleteTrackingHypervisor) Cleanup(context.Context) error {
	h.mu.Lock()
	h.calls = append(h.calls, "hypervisor")
	h.mu.Unlock()
	return nil
}

type deleteTrackingFSShare struct {
	FilesystemShare
	hypervisor *deleteTrackingHypervisor
}

func (f *deleteTrackingFSShare) Cleanup(context.Context) error {
	f.hypervisor.mu.Lock()
	f.hypervisor.calls = append(f.hypervisor.calls, "fsShare")
	f.hypervisor.mu.Unlock()
	return nil
}

func TestSandboxDeleteCleansHypervisorBeforeResourceController(t *testing.T) {
	wasRootless := rootless.IsRootless()
	rootless.SetRootless(false)
	t.Cleanup(func() { rootless.SetRootless(wasRootless) })

	hypervisor := &deleteTrackingHypervisor{}
	s := &Sandbox{
		ctx:        context.Background(),
		id:         "shutdown-delete",
		hypervisor: hypervisor,
		fsShare:    &deleteTrackingFSShare{hypervisor: hypervisor},
		store:      &mockPersistDriver{},
		containers: make(map[string]*Container),
		config:     &SandboxConfig{},
		state: types.SandboxState{
			State:             types.StateReady,
			SandboxCgroupPath: "/kata/nonexistent/shutdown-delete",
		},
	}

	require.NoError(t, s.Delete(context.Background()))
	hypervisor.mu.Lock()
	calls := append([]string(nil), hypervisor.calls...)
	hypervisor.mu.Unlock()
	require.Equal(t, []string{"hypervisor", "fsShare"}, calls)
}
