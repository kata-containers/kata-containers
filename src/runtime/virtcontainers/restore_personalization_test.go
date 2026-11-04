// SPDX-License-Identifier: Apache-2.0

package virtcontainers

import (
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	deviceManager "github.com/kata-containers/kata-containers/src/runtime/pkg/device/manager"
	"github.com/kata-containers/kata-containers/src/runtime/virtcontainers/types"
	"github.com/stretchr/testify/require"
)

type restoredWorkloadAgent struct {
	*restoreTrackingAgent
	frozen     bool
	resumeErr  error
	execErr    error
	resumedIDs []string
	commands   [][]string
}

func (a *restoredWorkloadAgent) resumeContainer(_ context.Context, _ *Sandbox, c Container) error {
	a.resumedIDs = append(a.resumedIDs, c.agentContainerID())
	if a.resumeErr != nil {
		return a.resumeErr
	}
	a.frozen = false
	return nil
}

func (a *restoredWorkloadAgent) PersonalizeRestoredSandbox(ctx context.Context, s *Sandbox) error {
	return (&kataAgent{}).PersonalizeRestoredSandbox(ctx, s)
}

func (a *restoredWorkloadAgent) exec(_ context.Context, _ *Sandbox, c Container, cmd types.Cmd) (*Process, error) {
	if c.agentContainerID() != "saved-workload" {
		return nil, errors.New("exec addressed the new host ID instead of the saved guest")
	}
	a.commands = append(a.commands, cmd.Args)
	// rustjail attaches the exec child to the container cgroup before waiting
	// for its startup handshake. A frozen workload cannot finish that handshake.
	if a.frozen {
		return nil, context.DeadlineExceeded
	}
	if a.execErr != nil {
		return nil, a.execErr
	}
	return &Process{Token: "personalize-exec"}, nil
}

func (a *restoredWorkloadAgent) waitProcess(context.Context, *Container, string) (int32, error) {
	return 0, nil
}

type personalizationEnvironmentAgent struct {
	*mockAgent
	t *testing.T
}

func (a *personalizationEnvironmentAgent) exec(ctx context.Context, _ *Sandbox, _ Container, cmd types.Cmd) (*Process, error) {
	// Exercise the actual runtime-to-agent conversion: the guest agent clears
	// inherited environment before looking up these unqualified executables.
	process, err := cmdToKataProcess(cmd)
	if err != nil {
		return nil, err
	}
	a.t.Logf("checking executable lookup for %q with environment %q", process.Args[0], process.Env)
	resolver := exec.CommandContext(ctx, "/bin/sh", "-c", "command -v \"$1\"", "lookup", process.Args[0])
	resolver.Env = process.Env
	out, err := resolver.CombinedOutput()
	if err != nil {
		return nil, fmt.Errorf("personalization executable lookup failed: %w: %s", err, out)
	}
	// Shells may install their own default PATH. Check the wire environment,
	// not that fallback: rustjail's find_file explicitly requires PATH.
	var path string
	for _, env := range process.Env {
		if strings.HasPrefix(env, "PATH=") {
			path = strings.TrimPrefix(env, "PATH=")
		}
	}
	if path == "" {
		return nil, errors.New("agent process environment has no executable search path")
	}
	return &Process{Token: "identity-exec"}, nil
}

func TestPersonalizeRestoredSandboxSuppliesExecutableSearchPath(t *testing.T) {
	agent := &personalizationEnvironmentAgent{mockAgent: &mockAgent{}, t: t}
	s := &Sandbox{id: "new-target", agent: agent, config: &SandboxConfig{RestoreConfig: &VMRestoreConfig{PendingWorkloadGuestID: "saved-workload"}}}
	require.NoError(t, (&kataAgent{}).PersonalizeRestoredSandbox(context.Background(), s))
}

func TestRestoreVMPersonalizesAfterStandaloneThaw(t *testing.T) {
	for _, tc := range []struct {
		name      string
		deferred  bool
		resumeErr error
		execErr   error
		wantError string
	}{
		{name: "standalone frozen checkpoint"},
		{name: "CRI adoption stays deferred", deferred: true},
		{name: "thaw failure stops restore", resumeErr: errors.New("thaw rejected"), wantError: "restore guest container resume failed"},
		{name: "personalization failure stops restore", execErr: errors.New("exec rejected"), wantError: "restored guest identity rewrite failed"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()
			for _, name := range []string{"memory", "state"} {
				require.NoError(t, os.WriteFile(filepath.Join(dir, name), []byte(name), 0o600))
			}
			network, err := NewNetwork(&NetworkConfig{DisableNewNetwork: true})
			require.NoError(t, err)
			agent := &restoredWorkloadAgent{
				restoreTrackingAgent: &restoreTrackingAgent{mockAgent: &mockAgent{}},
				frozen:               !tc.deferred, resumeErr: tc.resumeErr, execErr: tc.execErr,
			}
			hypervisor := &restoreTrackingHypervisor{mockHypervisor: &mockHypervisor{}}
			store := &mockPersistDriver{}
			s := &Sandbox{
				ctx: context.Background(), id: "new-target", agent: agent,
				hypervisor: hypervisor, network: network, store: store,
				devManager: deviceManager.NewDeviceManager("", false, "", 0, nil),
				containers: make(map[string]*Container),
				config: &SandboxConfig{
					HypervisorType: FirecrackerHypervisor,
					RestoreConfig: &VMRestoreConfig{
						SourcePath: dir, PendingWorkloadGuestID: "saved-workload",
						DeferWorkloadAdoption: tc.deferred,
					},
					Containers: []ContainerConfig{{ID: "new-host-task"}},
				},
			}
			err = s.restoreVM(context.Background(), nil)
			if tc.wantError != "" {
				require.ErrorContains(t, err, tc.wantError)
				require.Equal(t, 1, hypervisor.stopCalls)
				require.Zero(t, store.toDiskCalls)
				if tc.resumeErr != nil {
					require.Empty(t, agent.commands, "do not exec into a workload whose thaw failed")
				}
				return
			}
			require.NoError(t, err)
			require.Equal(t, types.StateRunning, s.state.State)
			require.Equal(t, 1, store.toDiskCalls)
			require.Len(t, agent.commands, 2, "hostname and machine-id must both be personalized")
			require.Equal(t, []string{"hostname", "new-target"}, agent.commands[0])
			require.Equal(t, "sh", agent.commands[1][0])
			if tc.deferred {
				require.Empty(t, agent.resumedIDs, "phase one must not resume/adopt the pending workload")
				require.Equal(t, "saved-workload", s.pendingWorkloadGuestID)
				require.Empty(t, s.adoptedWorkloadGuestID)
			} else {
				require.Equal(t, []string{"saved-workload"}, agent.resumedIDs)
				require.Equal(t, "saved-workload", s.containers["new-host-task"].process.Token)
			}
		})
	}
}
