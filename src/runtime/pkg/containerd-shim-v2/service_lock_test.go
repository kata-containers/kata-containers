// Copyright (c) 2026 Kata Contributors
//
// SPDX-License-Identifier: Apache-2.0

package containerdshim

import (
	"context"
	"syscall"
	"testing"

	taskAPI "github.com/containerd/containerd/api/runtime/task/v2"
	vc "github.com/kata-containers/kata-containers/src/runtime/virtcontainers"
	"github.com/stretchr/testify/require"
)

// TestAgentRPCsDoNotHoldServiceLock checks that task API calls release the
// shim-wide service mutex before calling into the sandbox. Those calls turn
// into agent RPCs that can block for a long time, and while one of them holds
// s.mu every other task API call (State, Delete, Kill, ...) waits behind it.
//
// The mock sandbox hooks run synchronously inside the RPC under test, so
// TryLock observes the mutex exactly as it is held during the agent call.
func TestAgentRPCsDoNotHoldServiceLock(t *testing.T) {
	tests := []struct {
		name string
		call func(*service) error
	}{
		{
			name: "Kill",
			call: func(s *service) error {
				_, err := s.Kill(context.Background(), &taskAPI.KillRequest{
					ID:     testContainerID,
					Signal: uint32(syscall.SIGTERM),
				})
				return err
			},
		},
		{
			name: "Stats",
			call: func(s *service) error {
				_, err := s.Stats(context.Background(), &taskAPI.StatsRequest{ID: testContainerID})
				return err
			},
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			var s *service
			agentCalled := false
			checkLockReleased := func() {
				agentCalled = true
				if !s.mu.TryLock() {
					t.Error("service mutex held during agent call")
					return
				}
				s.mu.Unlock()
			}

			s, _ = newStatsTestService(
				t,
				func(context.Context, string) (vc.ContainerStats, error) {
					checkLockReleased()
					return vc.ContainerStats{}, nil
				},
				func(context.Context, string, string, syscall.Signal, bool) error {
					checkLockReleased()
					return nil
				},
			)

			require.NoError(t, test.call(s))
			require.True(t, agentCalled, "agent call was not reached")
		})
	}
}
